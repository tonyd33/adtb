//! Contract: an insert forms the set of the records its source gives and fills each one, so it
//! draws one key for each element of that set, whatever comprehensions, unions, branches, calls
//! and groups the source is made of and however many of their bindings give one element. Two
//! inserts from one set draw apart, as an upsert's else branch does for each row it is run for,
//! and a row its `let` names keeps its key. With `rejects into` an insert fills a row for each
//! record of its source, told apart by its position, but for those it rejects. The
//! expected rows are worked out here, over lists of pairs, by neither the front end nor an
//! interpreter.

use std::collections::BTreeSet;

use adtb_testkit::scratch::Scratch;

use super::*;

const DECLS: &str = "type U = { id: Key us, g: I64, h: I64 }
relation us : U key id generate sequence
type V { id: Key vs } = A { n: I64 } | B { n: I64 }
relation vs : V key id generate sequence
type P = { id: Key ps, a: I64, b: I64 }
relation ps : P key id generate sequence
type T { id: Key ts } = L { a: I64 } | R { a: I64, b: I64 }
relation ts : T key id generate uuidv7
type F = { a: I64, b: I64 }
relation rj : RejectedRow key (load, line)
type N = { id: Key ns, p: Key ps, by: I64 }
relation ns : N key id generate sequence
fn halves (s: Set U) -> Set { a: I64, b: I64 } = from x in s select { a: x.g, b: 2 }
fn ones () -> Set { a: I64, b: I64 } = from x in us select { a: 1, b: 2 }
";

/// The rows of `us`, each its key, `g` and `h`.
const US: [User; 4] = [(1, 1, 1), (2, 1, 2), (3, 2, 2), (4, 1, 1)];

/// The rows of `vs`, each its key, whether it is an `A`, and `n`.
const VS: [(i64, bool, i64); 4] = [(1, true, 1), (2, false, 1), (3, true, 2), (4, true, 1)];

/// The inserts drawn per seed.
const EACH: usize = 24;

const SEEDS: u64 = 4;

/// A row of `us`: its key, `g` and `h`.
type User = (i64, i64, i64);

type Pair = (i64, i64);

/// What a field gives on a binding of type `B`.
type Of<B> = fn(&B) -> i64;

/// A set of records `{ a: I64, b: I64 }`: its text, and the pair each of its bindings gives.
struct Source {
    text: String,
    gives: Vec<Pair>,
}

impl Source {
    fn elements(&self) -> BTreeSet<Pair> {
        self.gives.iter().copied().collect()
    }
}

/// A field of a record given: its text and its value on a binding.
struct Given<B> {
    text: String,
    of: Of<B>,
}

struct Draw {
    rng: Rng,
    names: u32,
}

impl Draw {
    fn name(&mut self) -> String {
        self.names += 1;
        format!("x{}", self.names)
    }

    fn of_u(&mut self, x: &str) -> Given<User> {
        let (text, of): (String, Of<User>) = match self.rng.below(5) {
            0 => (format!("value(key {x})"), |u| u.0),
            1 | 2 => (format!("{x}.g"), |u| u.1),
            3 => (format!("{x}.h"), |u| u.2),
            _ => ("2".into(), |_| 2),
        };
        Given { text, of }
    }

    fn of_pair(&mut self, x: &str) -> Given<Pair> {
        let (text, of): (String, Of<Pair>) = match self.rng.below(5) {
            0 | 1 => (format!("{x}.a"), |p| p.0),
            2 => (format!("{x}.b"), |p| p.1),
            3 => (format!("{x}.a + {x}.b"), |p| p.0 + p.1),
            _ => ("2".into(), |_| 2),
        };
        Given { text, of }
    }

    /// Returns a comprehension.
    fn comprehension(&mut self, depth: u32) -> Source {
        let (x, y) = (self.name(), self.name());
        match self.rng.below(if depth == 0 { 3 } else { 6 }) {
            0 => {
                let (a, b) = (self.of_u(&x), self.of_u(&x));
                let g = 1 + self.rng.below(3) as i64;
                Source {
                    text: format!(
                        "from {x} in us where {x}.g <= {g} select {{ a: {}, b: {} }}",
                        a.text, b.text
                    ),
                    gives: (US.iter().filter(|u| u.1 <= g))
                        .map(|u| ((a.of)(u), (b.of)(u)))
                        .collect(),
                }
            }
            1 => {
                let (a, b) = (self.of_u(&x), self.of_u(&y));
                Source {
                    text: format!(
                        "from {x} in us, {y} in us select {{ a: {}, b: {} }}",
                        a.text, b.text
                    ),
                    gives: (US.iter())
                        .flat_map(|u| US.iter().map(move |w| (u, w)))
                        .map(|(u, w)| ((a.of)(u), (b.of)(w)))
                        .collect(),
                }
            }
            2 => Source {
                text: format!(
                    "from {x} in vs select {{ a: match {x} | A {y} -> {y}.n | B {y} -> {y}.n, b: 2 }}"
                ),
                gives: VS.iter().map(|v| (v.2, 2)).collect(),
            },
            3 => {
                let s = self.source(depth - 1);
                let (a, b) = (self.of_pair(&x), self.of_pair(&x));
                Source {
                    text: format!(
                        "from {x} in ({}) select {{ a: {}, b: {} }}",
                        s.text, a.text, b.text
                    ),
                    gives: (s.elements().iter())
                        .map(|p| ((a.of)(p), (b.of)(p)))
                        .collect(),
                }
            }
            4 => {
                let (s, t) = (self.source(depth - 1), self.source(depth - 1));
                let (a, b) = (self.of_pair(&x), self.of_pair(&y));
                let (left, right) = (s.elements(), t.elements());
                Source {
                    text: format!(
                        "from {x} in ({}), {y} in ({}) select {{ a: {}, b: {} }}",
                        s.text, t.text, a.text, b.text
                    ),
                    gives: (left.iter())
                        .flat_map(|p| right.iter().map(move |q| (p, q)))
                        .map(|(p, q)| ((a.of)(p), (b.of)(q)))
                        .collect(),
                }
            }
            _ => {
                let (s, t, r) = (self.source(depth - 1), self.source(depth - 1), self.name());
                let (left, right) = (s.elements(), t.elements());
                Source {
                    text: format!(
                        "from {x} in vs, {y} in (match {x} | A {r} -> ({}) | B {r} -> ({})) \
                         select {{ a: {y}.a, b: {y}.b }}",
                        s.text, t.text
                    ),
                    gives: (VS.iter())
                        .flat_map(|v| if v.1 { &left } else { &right })
                        .copied()
                        .collect(),
                }
            }
        }
    }

    /// Returns a set of any form.
    fn source(&mut self, depth: u32) -> Source {
        match self.rng.below(if depth == 0 { 5 } else { 8 }) {
            0 | 1 => self.comprehension(depth),
            2 => {
                let gives: Vec<Pair> = (0..2 + self.rng.below(3))
                    .map(|_| (1 + self.rng.below(2) as i64, 2))
                    .collect();
                let records: Vec<String> = (gives.iter())
                    .map(|(a, b)| format!("{{ a: {a}, b: {b} }}"))
                    .collect();
                Source {
                    text: format!("[{}]", records.join(", ")),
                    gives,
                }
            }
            3 => Source {
                text: "halves(us)".into(),
                gives: US.iter().map(|u| (u.1, 2)).collect(),
            },
            4 => Source {
                text: "ones()".into(),
                gives: US.iter().map(|_| (1, 2)).collect(),
            },
            5 => {
                let (s, t) = (self.source(depth - 1), self.source(depth - 1));
                Source {
                    text: format!("({}) union ({})", s.text, t.text),
                    gives: s.gives.into_iter().chain(t.gives).collect(),
                }
            }
            6 => {
                let (s, t) = (self.source(depth - 1), self.source(depth - 1));
                let first = self.rng.below(2) == 0;
                Source {
                    text: format!(
                        "if count(u for u in us) {} 4 then ({}) else ({})",
                        if first { "==" } else { "!=" },
                        s.text,
                        t.text
                    ),
                    gives: if first { s.gives } else { t.gives },
                }
            }
            _ => {
                let (s, x, k) = (self.source(depth - 1), self.name(), self.name());
                let elements = s.elements();
                let count = |b: i64| elements.iter().filter(|p| p.1 == b).count() as i64;
                Source {
                    text: format!(
                        "from {x} in ({}) group {x} by {x}.b into {k} \
                         select {{ a: count({x} for {x} in {k}), b: 2 }}",
                        s.text
                    ),
                    gives: (elements.iter().map(|p| p.1).collect::<BTreeSet<_>>())
                        .into_iter()
                        .map(|b| (count(b), 2))
                        .collect(),
                }
            }
        }
    }
}

/// An insert, and the records it gives: constructor, `a` and `b`, one for each binding.
struct Insert {
    text: String,
    gives: Vec<(i64, i64, i64)>,
    /// Whether the statement returns the number of rows its `let` binds.
    returns: bool,
    /// Whether it inserts a row for each record it gives, equal to another or not.
    each: bool,
    /// The query of the rows it inserts.
    rows: &'static str,
    /// The records of the file it reads, if any, which its text names `FILE`.
    file: Vec<Pair>,
    /// The position of each record it rejects.
    rejected: Vec<i64>,
}

/// Returns an insert of the rows a query makes of the records of a file or of `us`, with
/// `rejects into` or without.
fn loaded(d: &mut Draw) -> Insert {
    let x = d.name();
    let rejects = d.rng.below(4) > 0;
    let file: Vec<Pair> = if d.rng.below(4) == 0 {
        Vec::new()
    } else {
        (0..3 + d.rng.below(5))
            .map(|_| (1 + d.rng.below(2) as i64, 1 + d.rng.below(3) as i64))
            .collect()
    };
    let (source, records) = if file.is_empty() {
        let pairs = US.iter().map(|&(_, g, h)| (g, h)).collect();
        (format!("us select {{ a: {x}.g, b: {x}.h }}"), pairs)
    } else {
        let (a, b) = (d.of_pair(&x), d.of_pair(&x));
        let pairs = file.iter().map(|p| ((a.of)(p), (b.of)(p))).collect();
        let source = format!(
            "read_csv(FILE, F) select {{ a: {}, b: {} }}",
            a.text, b.text
        );
        (source, pairs)
    };
    let mut records: Vec<Pair> = records;
    let no = 1 + d.rng.below(4) as i64;
    let mut rejected = Vec::new();
    let mut from = format!("from {x} in {source}");
    if rejects && !file.is_empty() {
        from = from.replace(
            "select ",
            &format!("select match {x}.a + {x}.b == {no} | True -> reject \"no\" | False -> "),
        );
        let kept = |i: usize| file[i].0 + file[i].1 != no;
        rejected = (0..file.len())
            .filter(|&i| !kept(i))
            .map(|i| i as i64 + 1)
            .collect();
        let all = records.into_iter().enumerate();
        records = all.filter(|(i, _)| kept(*i)).map(|(_, r)| r).collect();
    }
    let into = if rejects { "rejects into rj" } else { "" };
    let form = d.rng.below(3);
    let text = match form {
        0 => format!("insert ps from ({from}) {into}"),
        1 => format!("insert ps from ({from}) unless conflict on key else skip {into}"),
        _ => format!(
            "transact let q = insert ps from ({from}) {into} return count({x} for {x} in q)"
        ),
    };
    Insert {
        text,
        gives: records.into_iter().map(|(a, b)| (2, a, b)).collect(),
        returns: form == 2,
        each: rejects,
        rows: ROWS,
        file,
        rejected,
    }
}

fn insert(d: &mut Draw) -> Insert {
    let depth = d.rng.below(3) as u32;
    let kind = d.rng.below(9);
    if kind > 6 {
        return loaded(d);
    }
    if kind == 5 {
        let (s, x) = (d.source(depth), d.name());
        let from = format!("insert ps from (from {x} in s select {{ a: {x}.a, b: {x}.b }})");
        return Insert {
            text: format!(
                "transact let s = {} let q = {from} let w = {from} \
                 insert ns from (from {x} in q select {{ p: key {x}, by: 3 }}) \
                 insert ns from (from {x} in w select {{ p: key {x}, by: 4 }}) \
                 return count({x} for {x} in q) + count({x} for {x} in w)",
                s.text
            ),
            gives: (s.gives.iter())
                .flat_map(|&(a, b)| [(3, a, b), (4, a, b)])
                .collect(),
            returns: true,
            each: false,
            rows: NAMED_ROWS,
            file: Vec::new(),
            rejected: Vec::new(),
        };
    }
    if kind == 6 {
        let g = 1 + d.rng.below(2) as i64;
        return Insert {
            text: format!(
                "insert us from (from u in us where u.g <= {g} select u) \
                 unless conflict on key else insert ps {{ a: old.g, b: 2 }}"
            ),
            gives: (US.iter().filter(|u| u.1 <= g))
                .map(|u| (2, u.1, 2))
                .collect(),
            returns: false,
            each: true,
            rows: ROWS,
            file: Vec::new(),
            rejected: Vec::new(),
        };
    }
    if kind == 0 {
        let (s, x) = (d.source(depth), d.name());
        return Insert {
            text: format!(
                "insert ts from (from {x} in ({}) select match {x}.a > 1 \
                 | True -> L {{ a: {x}.b }} | False -> R {{ a: {x}.a, b: {x}.b }})",
                s.text
            ),
            gives: (s.elements().iter())
                .map(|&(a, b)| if a > 1 { (0, b, 0) } else { (1, a, b) })
                .collect(),
            returns: false,
            each: false,
            rows: SUM_ROWS,
            file: Vec::new(),
            rejected: Vec::new(),
        };
    }
    if kind == 1 {
        let (s, x) = (d.source(depth), d.name());
        return Insert {
            text: format!(
                "transact let s = {} let q = insert ps from \
                 (from {x} in s select {{ a: {x}.a, b: {x}.b }}) return count({x} for {x} in q)",
                s.text
            ),
            gives: s.elements().iter().map(|&(a, b)| (2, a, b)).collect(),
            returns: true,
            each: false,
            rows: ROWS,
            file: Vec::new(),
            rejected: Vec::new(),
        };
    }
    let s = d.comprehension(depth);
    let gives = s.gives.iter().map(|&(a, b)| (2, a, b)).collect();
    let text = match kind {
        2 => format!(
            "insert ps from ({}) unless conflict on key else skip",
            s.text
        ),
        3 => format!(
            "transact let q = insert ps from ({}) return count(x for x in q)",
            s.text
        ),
        _ => format!("insert ps from ({})", s.text),
    };
    Insert {
        text,
        gives,
        returns: kind == 3,
        each: false,
        rows: ROWS,
        file: Vec::new(),
        rejected: Vec::new(),
    }
}

const ROWS: &str = "from p in ps select { c: 2, a: p.a, b: p.b, k: print(key p) }";
/// The rows of `ps` a row of `ns` names, each with the insert that names it.
const NAMED_ROWS: &str = "from n in ns, p in ps where key p == n.p \
    select { c: n.by, a: p.a, b: p.b, k: print(key p) }";
const SUM_ROWS: &str = "from t in ts select match t \
    | L x -> { c: 0, a: x.a, b: 0, k: print(key x) } \
    | R x -> { c: 1, a: x.a, b: x.b, k: print(key x) }";

/// Returns the records the rows of [`ROWS`], [`NAMED_ROWS`] or [`SUM_ROWS`] hold, ascending. Fail
/// when two rows have one key.
fn records(got: Got, text: &str) -> Vec<(i64, i64, i64)> {
    let Got::Rows(rows) = got else {
        panic!("`{text}`: the rows do not read: {got:?}")
    };
    let keys: BTreeSet<_> = rows.iter().map(|r| r.field("k")).collect();
    assert_eq!(
        keys.len(),
        rows.len(),
        "`{text}`: rows share a key: {rows:?}"
    );
    let mut out: Vec<_> = (rows.iter())
        .map(|r| {
            let int = |l: &str| match r.field(l) {
                Some(Value::Int(n)) => *n,
                other => panic!("`{text}`: field `{l}` is {other:?}"),
            };
            (int("c"), int("a"), int("b"))
        })
        .collect();
    out.sort_unstable();
    out
}

#[test]
fn an_insert_draws_a_key_for_each_record_given() {
    let us: Vec<String> = (US.iter())
        .map(|(k, g, h)| format!("U {{ id: us.key({k}), g: {g}, h: {h} }}"))
        .collect();
    let vs: Vec<String> = (VS.iter())
        .map(|(k, a, n)| {
            let c = if *a { "A" } else { "B" };
            format!("{c} {{ id: vs.key({k}), n: {n} }}")
        })
        .collect();
    let load = [
        format!("insert us from ([{}])", us.join(", ")),
        format!("insert vs from ([{}])", vs.join(", ")),
    ];
    let decls = DECLS.trim_end().split('\n');
    let verb = |l: &str| {
        if l.starts_with("fn ") {
            "define"
        } else {
            "add"
        }
    };
    let added: Vec<String> = decls.map(|l| format!("{} {l}", verb(l))).collect();
    let migration = format!("module app\nadd module app\n{}\n", added.join("\n"));
    let (mut merged, mut kept, mut named, mut ran_else) = (0, 0, 0, 0);
    let (mut apart, mut refused) = (0, 0);
    let dir = Scratch::new("differential", "inserts");
    let mut wrong = Vec::new();
    for seed in seeds_of(SEEDS) {
        let mut d = Draw {
            rng: Rng::new(seed),
            names: 0,
        };
        let inserts: Vec<Insert> = (0..EACH).map(|_| insert(&mut d)).collect();
        let mut fx = Fixture::new(DECLS);
        for w in &load {
            fx.ok(w);
        }
        process(&mut Sim::new(seed, Config::default()), |rt| {
            let db = open(rt.clone(), std::slice::from_ref(&migration));
            write(&db, &load);
            for (n, i) in inserts.iter().enumerate() {
                let path = dir.join(format!("{seed}-{n}.csv"));
                let path = path.to_str().expect("a scratch path is text");
                let lines = i.file.iter().map(|(a, b)| format!("{a},{b}\n"));
                let csv = format!("a,b\n{}", lines.collect::<String>());
                if !i.file.is_empty() {
                    std::fs::write(path, &csv).expect("the file is written");
                    rt.take_in(&dir, &|p| p.ends_with(path));
                    let of = |(line, (a, b)): (i64, &Pair)| Record {
                        source: path.to_owned(),
                        line,
                        raw: format!("{a},{b}"),
                        row: Ok(Value::Ctor(
                            0,
                            vec![("a".into(), Value::Int(*a)), ("b".into(), Value::Int(*b))],
                        )),
                    };
                    fx.files
                        .insert(path.to_owned(), (1..).zip(&i.file).map(of).collect());
                }
                let text = &i.text.replace("FILE", &format!("{path:?}"));
                let mut expected = i.gives.clone();
                expected.sort_unstable();
                if !i.each {
                    expected.dedup();
                }
                named += usize::from(i.rows == NAMED_ROWS);
                ran_else += usize::from(i.text.contains("else insert"));
                let distinct = i.gives.iter().collect::<BTreeSet<_>>().len();
                apart += usize::from(i.each && !i.file.is_empty() && distinct < i.gives.len());
                refused += usize::from(!i.rejected.is_empty());
                if expected.len() < i.gives.len() {
                    merged += 1;
                } else {
                    kept += 1;
                }
                let result = fx.ok(text);
                if i.returns {
                    let returned = Value::Int(expected.len() as i64);
                    let engine = engine_eval(&db, text);
                    if result != returned
                        || !matches!(&engine, Got::Rows(r) if *r == [returned.clone()])
                    {
                        wrong.push(format!(
                            "seed {seed}: `{text}` returns {result:?} on the reference and {engine:?} on the engine, not {returned:?}"
                        ));
                    }
                } else {
                    write(&db, std::slice::from_ref(text));
                }
                for (side, got) in [
                    ("reference", reference_eval(&fx, i.rows)),
                    ("engine", engine_eval(&db, i.rows)),
                ] {
                    let got = records(got, text);
                    if got != expected {
                        wrong.push(format!(
                            "seed {seed}: `{text}`: the {side} holds {got:?}, not {expected:?}"
                        ));
                    }
                }
                let line = "from r in rj select r.line";
                let lines = Got::Rows(i.rejected.iter().map(|&n| Value::Int(n)).collect());
                for (side, got) in [
                    ("reference", reference_eval(&fx, line)),
                    ("engine", engine_eval(&db, line)),
                ] {
                    if !got.agrees(&lines, 0.0) {
                        wrong.push(format!(
                            "seed {seed}: `{text}`: the {side} rejects {got:?}, not {lines:?}"
                        ));
                    }
                }
                let clear = "(delete n in ns, delete p in ps, delete t in ts, delete r in rj)";
                fx.ok(clear);
                write(&db, &[clear.into()]);
            }
            close(db);
        });
    }
    println!(
        "{merged} inserts gave a record twice, {kept} none; {named} blocks named their rows, \
         {ran_else} else branches drew; {apart} files with `rejects into` gave a record twice, \
         {refused} held a record rejected"
    );
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(8)].join("\n")
    );
    assert!(merged >= 20, "{merged} inserts gave a record twice");
    assert!(kept >= 10, "{kept} inserts gave no record twice");
    assert!(apart >= 4, "{apart} files gave a record twice");
    assert!(refused >= 4, "{refused} files held a record rejected");
    assert!(named >= 4, "{named} blocks named the rows of two inserts");
    assert!(
        ran_else >= 4,
        "{ran_else} upserts drew in their else branch"
    );
}

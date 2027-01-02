//! The values a migration makes, judged by the rule a statement that writes them meets.

use std::collections::{BTreeMap, BTreeSet};

use adtb::{CallOptions, Database, Error, Log, OpenError, RejectReason};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, count, every_case};

const FILE: &str = "app.adt";
const FIRST: &str = "module app
add module app
add type Pos = new I64 where self > 0
add type U = { id: Key us }
add relation us : U key id generate sequence
add type S = Lo
add constructor S.Hi
add type V = { s: I64, held0: I64 }
add type X { id: I64, v: V } = A { m: I64 } | B { m: I64 }
add relation xs : X key id
add type T = New | Past
add type K = { id: I64, t: T }
add relation ks : K key id
add type L = { id: I64, k: Key ks }
add relation ls : L key id
";

/// The rows of `us` have the ids 1 to this.
const TARGETS: i64 = 4;

/// The operator that makes a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    /// An `add field` to the header.
    Fill,
    /// A `move field` up, which fills the constructors that lack the field.
    Up,
    Split,
    Merge,
    /// An `add field` to a type a row holds a value of, beside the drop of its last field.
    Held,
}

/// The rule the value is held to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rule {
    Domain,
    Reference,
    OptionalReference,
    Check,
    Unique,
    Key,
    /// A value of a constructor no operator enabled.
    Stage,
}

const PAIRS: [(Op, Rule); 28] = [
    (Op::Fill, Rule::Domain),
    (Op::Fill, Rule::Reference),
    (Op::Fill, Rule::OptionalReference),
    (Op::Fill, Rule::Check),
    (Op::Fill, Rule::Unique),
    (Op::Fill, Rule::Key),
    (Op::Up, Rule::Domain),
    (Op::Up, Rule::Reference),
    (Op::Up, Rule::OptionalReference),
    (Op::Up, Rule::Check),
    (Op::Up, Rule::Unique),
    (Op::Up, Rule::Key),
    (Op::Split, Rule::Domain),
    (Op::Split, Rule::Reference),
    (Op::Split, Rule::Check),
    (Op::Split, Rule::Unique),
    (Op::Merge, Rule::Domain),
    (Op::Merge, Rule::Reference),
    (Op::Merge, Rule::Check),
    (Op::Merge, Rule::Unique),
    (Op::Held, Rule::Domain),
    (Op::Held, Rule::Check),
    (Op::Held, Rule::Unique),
    (Op::Fill, Rule::Stage),
    (Op::Up, Rule::Stage),
    (Op::Split, Rule::Stage),
    (Op::Merge, Rule::Stage),
    (Op::Held, Rule::Stage),
];

/// Each value a row of a constructor is given: `m` times the first number, plus the second.
type Given = BTreeMap<String, (i64, i64)>;

impl Rule {
    fn ty(self) -> &'static str {
        match self {
            Rule::Domain => "Pos",
            Rule::Reference => "Key us",
            Rule::OptionalReference => "Option (Key us)",
            Rule::Check | Rule::Unique | Rule::Key => "I64",
            Rule::Stage => "S",
        }
    }

    /// Returns the text of the value of number `n`, itself a text.
    fn value(self, n: &str) -> String {
        match self {
            Rule::Domain => format!("Pos({n})"),
            Rule::Reference => format!("us.key({n})"),
            Rule::OptionalReference => format!("Some {{ value: us.key({n}) }}"),
            Rule::Check | Rule::Unique | Rule::Key => n.to_owned(),
            Rule::Stage => match n.parse::<i64>() {
                Ok(n) => if n < 0 { "Hi" } else { "Lo" }.to_owned(),
                Err(_) => format!("(if {n} < 0 then Hi else Lo)"),
            },
        }
    }

    /// Returns the number the field to move up holds before, in a row of `m`, which breaks no rule.
    fn before(self, m: i64) -> i64 {
        match self {
            Rule::Unique | Rule::Key => m + 10,
            Rule::Domain
            | Rule::Reference
            | Rule::OptionalReference
            | Rule::Check
            | Rule::Stage => 1,
        }
    }

    /// Returns the ids of the rows that break the rule when each of `made` holds its number.
    fn broken(self, made: &BTreeMap<i64, i64>) -> BTreeSet<i64> {
        let shared = |n: &i64| made.values().filter(|of| *of == n).count() > 1;
        let breaks = |n: &i64| match self {
            Rule::Domain => *n <= 0,
            Rule::Reference | Rule::OptionalReference => !(1..=TARGETS).contains(n),
            Rule::Check => *n >= 5,
            Rule::Unique | Rule::Key => shared(n),
            Rule::Stage => *n < 0,
        };
        let broken = made.iter().filter(|(_, n)| breaks(n));
        broken.map(|(id, _)| *id).collect()
    }
}

/// A constructor of `X`, with its own fields after `m`, each with its type.
#[derive(Clone, Debug)]
struct Ctor {
    name: String,
    own: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
struct Row {
    ctor: String,
    m: i64,
    /// The text of each value, by field.
    values: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
struct World {
    /// The fields of the header after `id` and `v`.
    header: Vec<String>,
    held: String,
    ctors: Vec<Ctor>,
    rows: BTreeMap<i64, Row>,
}

impl World {
    /// Returns row `id` as a query prints it.
    fn shown(&self, id: i64) -> String {
        let row = &self.rows[&id];
        let ctor = self.ctors.iter().find(|c| c.name == row.ctor).unwrap();
        let mut parts = vec![format!("id: {id}")];
        let held = &self.held;
        parts.push(format!(
            "v: V {{ s: {}, {held}: {} }}",
            row.m, row.values[held]
        ));
        let value = |f: &String| format!("{f}: {}", row.values[f]);
        parts.extend(self.header.iter().map(value));
        parts.push(format!("m: {}", row.m));
        parts.extend(ctor.own.iter().map(|(f, _)| value(f)));
        format!("{} {{ {} }}", row.ctor, parts.join(", "))
    }

    /// Returns the declaration of constructor `name` with the own fields of `of` and `field`.
    fn declared(name: &str, of: &[(String, String)], field: &str) -> String {
        let own = of.iter().map(|(f, ty)| format!("{f}: {ty}, "));
        let own: String = own.collect();
        format!("{name} {{ m: I64, {own}{field} }}")
    }

    /// Returns a row of constructor `name` that carries `m` and the fields of `of` of `r`, and
    /// gives `field`.
    fn carrying(name: &str, of: &[(String, String)], field: &str) -> String {
        let own: String = of.iter().map(|(f, _)| format!("{f}: r.{f}, ")).collect();
        format!("{name} {{ m: r.m, {own}{field} }}")
    }
}

/// A migration drawn: an operator it needs first, that which makes the value, the clause the rule adds and the
/// world it leaves.
struct Drawn {
    before: Option<String>,
    makes: String,
    clause: Option<String>,
    to: World,
    /// The number each row is given.
    made: BTreeMap<i64, i64>,
}

/// Returns the migration `n` of `op` over `w`, giving each value that `rule` is over.
fn drawn(rng: &mut Rng, w: &World, op: Op, rule: Rule, n: usize) -> Drawn {
    let field = format!("f{n}");
    let mut given = Given::new();
    for c in &w.ctors {
        given.insert(
            c.name.clone(),
            (rng.below(3) as i64 - 1, rng.below(9) as i64 - 2),
        );
    }
    let of = |given: &Given, c: &str, m: &str| {
        let (a, b) = given[c];
        rule.value(&format!("({m} * ({a}) + ({b}))"))
    };
    let arms = |given: &Given, but: Option<&str>| -> String {
        let cs = w.ctors.iter().filter(|c| Some(c.name.as_str()) != but);
        cs.map(|c| format!("\n  | {} r -> {}", c.name, of(given, &c.name, "r.m")))
            .collect()
    };
    let ty = rule.ty();
    let typed = format!("{field}: {ty}");
    let mut to = w.clone();
    let mut on = "xs".to_owned();
    let mut path = field.clone();
    let first = w.ctors[0].clone();
    let mut before = None;
    let makes = match op {
        Op::Fill => {
            to.header.push(field.clone());
            format!("add field X.{typed} fill match{}", arms(&given, None))
        }
        Op::Up => {
            // The field moved up is the last of its constructor, added by the migration before.
            let (up, _) = to.ctors[0].own.pop().expect("the field to move");
            to.header.push(up.clone());
            path.clone_from(&up);
            let arms = arms(&given, Some(&first.name));
            format!("move field X.{}.{up} to X fill match{arms}", first.name)
        }
        Op::Split => {
            let (p, q) = (format!("P{n}"), format!("Q{n}"));
            let gives = format!("{field}: {}", of(&given, &first.name, "r.m"));
            let own = [first.own.clone(), vec![(field.clone(), ty.to_owned())]].concat();
            to.ctors.remove(0);
            for name in [&q, &p] {
                let (name, own) = (name.clone(), own.clone());
                to.ctors.insert(0, Ctor { name, own });
            }
            on = format!("xs.({p} | {q})");
            format!(
                "split constructor X.{0} into {1} | {2}\n  by match\n    | {0} r if r.m > 2 -> {3}\n    | {0} r -> {4}",
                first.name,
                World::declared(&p, &first.own, &typed),
                World::declared(&q, &first.own, &typed),
                World::carrying(&p, &first.own, &gives),
                World::carrying(&q, &first.own, &gives),
            )
        }
        Op::Merge => {
            let (c, d) = (&w.ctors[0].name, &w.ctors[1].name);
            let name = format!("M{n}");
            let arm = |c: &str| {
                let gives = format!("d{n}: {c}, {field}: {}", of(&given, c, "r.m"));
                format!("\n    | {c} r -> {}", World::carrying(&name, &[], &gives))
            };
            to.ctors.drain(..2);
            let tag = (format!("d{n}"), format!("D{n}"));
            before = Some(format!("add type D{n} = {c} | {d}"));
            let own = vec![tag.clone(), (field.clone(), ty.to_owned())];
            let merged = World::declared(&name, &[tag], &typed);
            to.ctors.insert(
                0,
                Ctor {
                    name: name.clone(),
                    own,
                },
            );
            on = format!("xs.{name}");
            format!(
                "merge constructor X.({c} | {d}) into {merged}\n  by match{}{}",
                arm(c),
                arm(d)
            )
        }
        Op::Held => {
            before = Some(format!("drop field V.{}", w.held));
            let a = given[&first.name];
            given.values_mut().for_each(|of| *of = a);
            to.held.clone_from(&field);
            path = format!("v.{field}");
            format!(
                "add field V.{typed} fill match\n  | V r -> {}",
                of(&given, &first.name, "r.s")
            )
        }
    };
    let mut made = BTreeMap::new();
    for (id, row) in &mut to.rows {
        let gets = match op {
            Op::Fill | Op::Held => true,
            Op::Up => row.ctor != first.name,
            Op::Split => row.ctor == first.name,
            Op::Merge => row.ctor == first.name || row.ctor == w.ctors[1].name,
        };
        let name = path.trim_start_matches("v.").to_owned();
        if gets {
            let (a, b) = given[&row.ctor];
            let n = row.m * a + b;
            made.insert(*id, n);
            row.values.insert(name, rule.value(&n.to_string()));
        } else if op == Op::Up {
            // What the migration before gave it.
            made.insert(*id, rule.before(row.m));
        }
        match op {
            Op::Split if gets => {
                row.ctor = format!("{}{n}", if row.m > 2 { "P" } else { "Q" });
            }
            Op::Merge if gets => {
                let was = std::mem::replace(&mut row.ctor, format!("M{n}"));
                row.values.insert(format!("d{n}"), was);
            }
            Op::Fill | Op::Up | Op::Held | Op::Split | Op::Merge => {}
        }
    }
    let clause = match rule {
        Rule::Check => Some(format!("add check ok{n} on {on} ({path} < 5)")),
        Rule::Unique => Some(format!("add unique ({path}) in {on}")),
        Rule::Key => Some(format!("rekey relation xs key ({path})")),
        Rule::Domain | Rule::Reference | Rule::OptionalReference | Rule::Stage => None,
    };
    Drawn {
        before,
        makes,
        clause,
        to,
        made,
    }
}

/// The file on `rt` with the log so far.
struct Run<'r> {
    rt: &'r SimRuntime,
    log: Vec<String>,
}

impl Run<'_> {
    /// Apply the migration of operators `ops`. Returns the database, or the operator and the detail
    /// of the refusal, the log then as it was.
    fn migrate(&mut self, ops: &str) -> Result<Database<SimRuntime>, (String, String)> {
        self.log.push(format!("module app\n{ops}\n"));
        match open::open(self.rt, FILE, &Log::new(&self.log), &open::options(2)) {
            Ok(db) => Ok(db),
            Err(OpenError::MigrationRefused {
                reason:
                    Error::Rejected {
                        reason: RejectReason::SchemaRefused { operator, detail },
                    },
                ..
            }) => {
                self.log.pop();
                Err((operator, detail))
            }
            Err(e) => panic!("{ops}: {e:?}"),
        }
    }

    fn must(&mut self, ops: &str) {
        let db = self.migrate(ops);
        db.unwrap_or_else(|e| panic!("{ops}: {e:?}"))
            .close()
            .unwrap();
    }
}

fn run_text(db: &Database<SimRuntime>, text: &str) {
    let done = db.query_text(text, &[], &CallOptions::default());
    done.unwrap_or_else(|e| panic!("{text}: {e:?}"));
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap()
}

/// Assert that refusal (`operator`, `detail`) names the operator and the constraint of `d`, and each
/// row of `broken` alone.
fn refused(
    d: &Drawn,
    rule: Rule,
    broken: &BTreeSet<i64>,
    (operator, detail): (&str, &str),
    of: &str,
) {
    let by = match rule {
        Rule::Domain | Rule::Reference | Rule::OptionalReference | Rule::Stage => &d.makes,
        Rule::Check | Rule::Unique | Rule::Key => d.clause.as_ref().unwrap(),
    };
    assert_eq!(first_line(by), operator, "{of}: {detail}");
    if rule == Rule::Stage {
        let why = detail.trim_start_matches("xs: ");
        assert_eq!(
            "it gives a value of `S.Hi`, which is declared; enable it in the same migration", why,
            "{of}"
        );
        return;
    }
    let field = |text: &str| -> String {
        let at = text.find(':').expect("a typed field");
        let word = |c: char| c.is_ascii_alphanumeric();
        text[..at].rsplit(|c| !word(c)).next().unwrap().to_owned()
    };
    let own = |ctor: &str| match d.to.header.last() {
        Some(up) if d.makes.starts_with("move") => format!("app::xs.{up}"),
        _ if d.makes.starts_with("add") => format!("app::xs.{}", field(&d.makes)),
        _ => {
            let c = d.to.ctors.iter().find(|c| c.name == ctor).unwrap();
            format!("app::xs.{ctor}.{}", c.own.last().unwrap().0)
        }
    };
    let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
    for id in broken {
        let name = match rule {
            Rule::Domain => "app::Pos.domain".to_owned(),
            Rule::Reference | Rule::OptionalReference => own(&d.to.rows[id].ctor),
            Rule::Check => format!("app::{}", operator.split(' ').nth(2).unwrap()),
            Rule::Unique | Rule::Key | Rule::Stage => {
                assert!(
                    detail.starts_with("rows of xs share the key "),
                    "{of}: {detail}"
                );
                return;
            }
        };
        let shown = d.to.shown(*id);
        assert!(detail.contains(&shown), "{of}: {shown} in {detail}");
        *by_name.entry(name).or_default() += shown.len() + 2;
    }
    let mut length = by_name.len() - 1;
    for (name, rows) in &by_name {
        let head = format!("constraint {name} is violated by ");
        assert!(detail.contains(&head), "{of}: {head} in {detail}");
        length += head.len() + rows - 2;
    }
    assert_eq!(length, detail.len(), "{of}: {detail}");
}

type Reached = BTreeMap<(Op, Rule, bool), usize>;

/// Returns each pair of [`PAIRS`] with whether its value breaks the rule: both ways under the profile
/// `deep`, and by default broken beside each rule of a type and whole beside some others.
fn drawn_pairs() -> impl Iterator<Item = ((Op, Rule), bool)> {
    PAIRS.iter().enumerate().flat_map(|(i, p)| {
        let typed = matches!(p.1, Rule::Domain | Rule::Reference | Rule::Stage);
        let by_default = move |b: bool| b == typed && (typed || i % 7 == 4);
        [false, true]
            .into_iter()
            .filter(move |b| every_case() || by_default(*b))
            .map(|b| (*p, b))
    })
}

/// Take on `rt` each of [`drawn_pairs`] once, in a drawn order.
fn case(rt: &SimRuntime, seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let ctor = |name: &str| Ctor {
        name: name.to_owned(),
        own: Vec::new(),
    };
    let from = rng.below(7) as i64;
    let rows = (1..=4 + rng.below(3) as i64).map(|id| {
        let row = Row {
            ctor: ["A", "B"][rng.below(2) as usize].to_owned(),
            m: (id * 3 + from) % 7,
            values: BTreeMap::from([("held0".to_owned(), id.to_string())]),
        };
        (id, row)
    });
    let mut w = World {
        header: Vec::new(),
        held: "held0".to_owned(),
        rows: rows.collect(),
        ctors: vec![ctor("A"), ctor("B")],
    };
    let mut run = Run {
        rt,
        log: vec![FIRST.to_owned()],
    };
    let db = open::opened(rt, FILE, &Log::new(&run.log), &open::options(2));
    let targets = (1..=TARGETS).map(|id| format!("U {{ id: us.key({id}) }}"));
    let targets = targets.collect::<Vec<_>>().join(", ");
    run_text(&db, &format!("insert us from [{targets}]"));
    let rows = w.rows.keys().map(|id| w.shown(*id));
    let rows = rows.collect::<Vec<_>>().join(", ");
    run_text(&db, &format!("insert xs from [{rows}]"));
    run_text(&db, "insert ks { id: 1, t: Past }");
    run_text(&db, "insert ls { id: 1, k: ks.key(1) }");
    db.close().unwrap();
    let mut order: Vec<_> = drawn_pairs().collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i as u64 + 1) as usize);
    }
    // What drops the clause the last migration applied added, before the next one's operators.
    let mut undo = String::new();
    for (n, ((op, rule), breaks)) in order.into_iter().enumerate() {
        let n = n + 1;
        let mut before = undo.clone();
        let mut on = w.clone();
        if matches!(op, Op::Merge | Op::Up) && w.ctors.len() < 2 {
            let d = drawn(&mut rng, &w, Op::Split, Rule::Check, 100 + n);
            before = format!("{before}{}\n", d.makes);
            on = d.to;
        }
        if op == Op::Up {
            let c = &mut on.ctors[0];
            let up = format!("f{n}");
            let n = match rule {
                Rule::Unique | Rule::Key => "r.m + 10",
                Rule::Domain
                | Rule::Reference
                | Rule::OptionalReference
                | Rule::Check
                | Rule::Stage => "1",
            };
            run.must(&format!(
                "{before}add field X.{0}.{up}: {1} fill match\n  | {0} r -> {2}",
                c.name,
                rule.ty(),
                rule.value(n)
            ));
            c.own.push((up.clone(), rule.ty().to_owned()));
            for row in on.rows.values_mut().filter(|r| r.ctor == c.name) {
                let n = rule.before(row.m).to_string();
                row.values.insert(up.clone(), rule.value(&n));
            }
            w = on.clone();
            (before, undo) = (String::new(), String::new());
        }
        let wanted = (0..40).map(|_| drawn(&mut rng, &on, op, rule, n));
        let wanted = wanted
            .into_iter()
            .find(|d| rule.broken(&d.made).is_empty() != breaks);
        let Some(d) = wanted else { continue };
        let broken = rule.broken(&d.made);
        let of = format!("seed {seed}, step {n}: {op:?} {rule:?} {}", d.makes);
        let parts = [d.before.as_ref(), Some(&d.makes), d.clause.as_ref()];
        let ops: Vec<&str> = parts.into_iter().flatten().map(String::as_str).collect();
        let ops = format!("{before}{}", ops.join("\n"));
        match run.migrate(&ops) {
            Err((operator, detail)) => {
                assert!(breaks, "{of}: {operator}: {detail}");
                refused(&d, rule, &broken, (&operator, &detail), &of);
            }
            Ok(db) => {
                assert!(!breaks, "{of} breaks {broken:?}");
                w = d.to;
                let mut got = api::query(&db, "from x in xs select x");
                got.sort();
                let mut want: Vec<String> = w.rows.keys().map(|id| w.shown(*id)).collect();
                want.sort();
                assert_eq!(want, got, "{of}");
                db.close().unwrap();
                undo = match (rule, d.clause) {
                    (Rule::Check, _) => format!("drop check ok{n}\n"),
                    (Rule::Unique, Some(c)) => format!("{}\n", c.replacen("add", "drop", 1)),
                    (Rule::Key, _) => "rekey relation xs key id\n".to_owned(),
                    _ => String::new(),
                };
            }
        }
        *reached.entry((op, rule, breaks)).or_default() += 1;
    }
    // A key to a row that holds a value closed since is carried.
    run.must("deprecate T.Past");
    run.must("rekey relation ks key (t)\n  carry L.k");
    let db = open::opened(rt, FILE, &Log::new(&run.log), &open::options(2));
    let carried = api::query(&db, "from l in ls select l.k == ks.key(Past)");
    assert_eq!(vec!["True"], carried);
    let found = api::query(&db, "verify");
    assert!(found.is_empty(), "seed {seed}: {found:?}");
    db.close().unwrap();
}

/// Contract: a value a migration makes is held to its domain, its reference, the state of its
/// constructor, and each check, unique and key over it, as a statement that writes it is. A migration
/// that breaks one is refused, naming the operator and the constructor or the constraint and the rows, and leaves the file as it was; any other leaves the
/// rows its operators state.
#[test]
fn a_migration_is_refused_exactly_when_a_value_it_makes_breaks_a_rule() {
    let mut reached = Reached::new();
    for seed in 0..count(1) {
        let mut sim = Sim::new(seed, Config::default());
        process::run(&mut sim, |rt| case(&rt, seed, &mut reached));
    }
    for ((op, rule), breaks) in drawn_pairs() {
        let what = format!("{op:?} beside {rule:?}, broken: {breaks}");
        let n = reached.get(&(op, rule, breaks)).copied();
        assert_reached(&what, n.unwrap_or_default(), 1);
    }
}

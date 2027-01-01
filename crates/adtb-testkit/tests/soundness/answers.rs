//! What a query answers over databases that differ only in a field it is not charged for.

use adtb::{CallOptions, CreateOptions, Database as Engine, Log, OpenOptions};
use adtb_lang::reads;
use adtb_sim::{Config, Outcome, Sim};
use adtb_testkit::fixture::Fixture;
use adtb_testkit::{Rng, fuzz};

use super::reads::registered;
use super::seeds;

/// Queries drawn per default run.
const SEEDS: u64 = 400;

/// What a drawn query reads of the rows of its sets, each `ROWS` one of [`SETS`].
const TEXTS: [&str; 10] = [
    "count(q for q in ROWS)",
    "from q in ROWS select q.n / (q.n - 2)",
    "from q in ROWS group q by q.n into h select count(m for m in (from n in h select n))",
    "from q in ROWS, y in (if q.n == 1 then ROWS else ROWS) group { a: y } by 1 into h select count(m for m in (from n in h select n))",
    "count(q for q in (from x in ROWS select { a: x }))",
    "count(q for q in (from x in ROWS, y in (if x.who == \"a\" then ROWS else ROWS) select { a: y }))",
    "count(q for q in (from x in ROWS where x.n == 1 from y in (if x.who == \"a\" then ROWS else ROWS) select { a: y }))",
    "count(q for q in (from x in ROWS, y in ROWS, z in [if x.n == 1 then x else y] select { a: z }))",
    "count(q for q in (from x in ROWS, y in ROWS where x.who == y.who select { a: x, b: y }))",
    "count(q for q in ROWS where q.note == \"same\")",
];

/// Each set of rows a query ranges over, the first three holding no other, `#` the number of its
/// variables.
const SETS: [&str; 11] = [
    "staff",
    "alumni",
    "at commit PAST { staff }",
    "(from x# in ROWS where x#.n < 2 select x#)",
    "(from x# in ROWS, y# in ROWS select x#)",
    "(from x# in ROWS, y# in (if x#.who == \"a\" then ROWS else ROWS) select y#)",
    "(from x# in ROWS where x#.n == 1 from y# in (if x#.who == \"a\" then ROWS else ROWS) select y#)",
    "(ROWS union ROWS)",
    "(from x# in ROWS group x# by x#.n into g# from y# in g# select y#)",
    "(from x# in (from y# in ROWS group y# by y#.n into g# select { s: g# }) from z# in x#.s select z#)",
    "(fix f# = ROWS union (from y# in f# where y#.n == 1 select y#) in from y# in f# select y#)",
];

/// What the texts that are not charged for the field hold, and the fewest of them that hold each
/// per [`SEEDS`] seeds, and at least one.
const FLOORS: [(&[&str], usize); 5] = [
    (&[], 40),
    (&[" then "], 8),
    (&["staff", "alumni"], 8),
    (&["staff", "PAST"], 12),
    (&["group"], 16),
];

/// Returns the query of `seed`, over sets of sets to a few levels.
fn drawn(seed: u64) -> String {
    let rng = &mut Rng::new(seed);
    let mut text = (*rng.pick(&TEXTS)).to_owned();
    for n in 0.. {
        let Some(at) = text.find("ROWS") else { break };
        let of = rng.pick(if n < 6 { &SETS } else { &SETS[..3] });
        text.replace_range(at..at + 4, &of.replace('#', &n.to_string()));
    }
    text
}

/// Returns the answers to `texts` over rows `staff` and `alumni` share, each text at the state
/// before each row of `staff` with key "a" or "b" is given `note`.
fn answers(texts: &[String], note: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut sim = Sim::new(0, Config::default());
    let end = sim.run(|rt| {
        let log = adtb_conformance::migrations(&fuzz::reads_schema()).expect("migrations");
        let options = OpenOptions {
            create: Some(CreateOptions::default()),
            ..OpenOptions::default()
        };
        let db = Engine::open_in(rt, "answers.adt", &Log::new(log), &options).expect("open");
        let run = |text: &str| db.query_text(text, &[], &CallOptions::default());
        run("set setting RetentionWindow = { length: 1h }").expect("the setting");
        let rows = r#"[{ who: "a", n: 1, note: "same" }, { who: "b", n: 2, note: "same" }, { who: "c", n: 1, note: "same" }]"#;
        let past = run(&format!("insert staff from {rows}\ninsert alumni from {rows}"))
            .expect("the rows")
            .commit
            .expect("a write commits");
        run(&format!(
            "update p in staff where p.who != \"c\" set {{ p with note: \"{note}\" }}"
        ))
        .expect("the notes");
        let past = format!(
            "Position {{ epoch: {}, lsn: {}, history: {} }}",
            past.epoch, past.lsn, past.history
        );
        for text in texts {
            let got = run(&text.replace("PAST", &past)).map(|got| got.items);
            out.push(format!("{got:?}"));
        }
        db.close().expect("close");
    });
    assert!(matches!(end, Outcome::Finished), "{end:?}");
    out
}

/// Contract: a query not charged for a field answers alike, a fault included, over databases that
/// differ only in it. `staff` and `alumni`, and two states of `staff`, hold equal rows in one and
/// not in the other.
#[test]
fn a_query_answers_alike_over_a_field_it_is_not_charged_for() {
    let schema = fuzz::reads_schema();
    let fx = Fixture::new(schema.strip_prefix("module app\n").expect("module `app`"));
    let (module, ty) = (
        fx.schema().module_named("app").expect("the module"),
        fx.ctor("Pay", "Pay").0,
    );
    let past = "Position { epoch: 0, lsn: 0, history: 0 }";
    let seeds = seeds(SEEDS);
    let cases = seeds.clone().count();
    let (mut admitted, mut refused) = (Vec::new(), 0);
    for text in seeds.map(drawn) {
        let query = registered(&fx, module, &text.replace("PAST", past)).expect("it checks");
        let reads = reads::of(fx.compiled(), query.source()).expect("it is within the limit");
        let noted = (reads.fields().keys())
            .any(|f| f.def() == ty && fx.schema().ty(ty).field_def(*f).name == "note");
        if noted {
            refused += 1;
        } else {
            admitted.push(text);
        }
    }
    let leaks: Vec<_> = (answers(&admitted, "same").into_iter())
        .zip(answers(&admitted, "else"))
        .zip(&admitted)
        .filter(|((one, other), _)| one != other)
        .collect();
    let floors = FLOORS.map(|(held, per)| {
        let n = admitted
            .iter()
            .filter(|text| held.iter().all(|held| text.contains(held)))
            .count();
        (held, n, (per * cases / SEEDS as usize).max(1))
    });
    eprintln!("refused {refused}; {floors:?}");
    assert!(
        leaks.is_empty(),
        "{} leak: {:#?}",
        leaks.len(),
        &leaks[..leaks.len().min(5)]
    );
    assert!(refused > 0 && floors.iter().all(|(_, n, floor)| n >= floor));
}

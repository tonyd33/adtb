//! The engine against the reference over texts that call one function twice with one argument, in
//! queries, in writes and in a constraint the writes break. The reference runs each text as
//! checked and in its normal form, which agree.

use adtb::testing::{Rewrites, with_rewrites};
use adtb_testkit::calls::{CONSTRAINTS, Case, case};

use super::{
    AssertUnwindSafe, CallOptions, Config, Database, Fixture, Got, Reason, SHOWN, Sim, SimRuntime,
    Value, close, engine_failed, got_of, open, panic, panic_message, process, profile,
    reference_aborted, seeds_of, write,
};

/// Cases per default run, [`profile::deep`] sized.
const CASES: u64 = 10;

const QUERIES: usize = 12;

const WRITES: usize = 8;

/// The start of the engine's refusal of a text that grows past what this build compiles.
const SPENT: &str = "the text spends past this build's limits";

/// The queries that read what a write changed.
const STATE: [&str; 3] = [
    "from u in us select u",
    "from o in os select o",
    "from p in ps select p",
];

/// What a run reached.
#[derive(Debug, Default)]
struct Seen {
    /// The queries with a row, and the writes that change one, that hold a call under a generator
    /// over the same call.
    queries: usize,
    writes: usize,
    /// The writes the constraint of each shape refused.
    refused: [usize; CONSTRAINTS],
    /// The statements the engine refuses for their size.
    spent: usize,
}

/// The reference and the engine holding one case.
struct Pair<'a> {
    fx: Fixture,
    db: &'a Database<SimRuntime>,
    decls: &'a str,
}

impl Pair<'_> {
    /// Run the query or write `text` on both sides, on the engine under each of `rewrites`. Returns
    /// what every run gives, `None` when the engine refuses the text for its size, or how one
    /// differs.
    fn run(&mut self, text: &str, rewrites: &[Rewrites]) -> Result<Option<Got>, String> {
        let want = match self.fx.text(text) {
            Ok(vs) => Got::Rows(vs.into_iter().flat_map(elements).collect()),
            Err((_, a)) => reference_aborted(a),
        };
        for rw in rewrites {
            let got = with_rewrites(*rw, || engine_got(self.db, text));
            if matches!(&got, Got::Refused(m) if m.starts_with(SPENT)) {
                return Ok(None);
            }
            if want != got || matches!(want, Got::Refused(_)) {
                let decls = self.decls;
                return Err(format!(
                    "{text}\nreference: {want:?}\nengine: {got:?}, {rw:?}\n{decls}"
                ));
            }
        }
        Ok(Some(want))
    }
}

/// Returns how the query or write `text` ends on the engine, a write with the value the reference
/// gives it.
fn engine_got(db: &Database<SimRuntime>, text: &str) -> Got {
    let mut results = match db.query_text(text, &[], &CallOptions::default()) {
        Ok(r) => r,
        Err(e) => return engine_failed(e),
    };
    match results.items.pop() {
        Some(rows) => got_of(rows),
        None => Got::Rows(vec![Value::Record(Vec::new())]),
    }
}

fn elements(v: Value) -> Vec<Value> {
    match v {
        Value::Set(s) => s.into_iter().collect(),
        v => vec![v],
    }
}

/// Run each statement of `c` on both sides, counting what it reaches in `seen`. Fail with the
/// first they differ on.
fn agree(p: &mut Pair<'_>, c: &Case, seen: &mut Seen) -> Result<(), String> {
    for q in &c.queries {
        let Some(got) = p.run(&q.text, &[Rewrites::ALL, Rewrites::NONE])? else {
            seen.spent += 1;
            continue;
        };
        let some = matches!(got, Got::Rows(r) if !r.is_empty());
        seen.queries += usize::from(q.nested && some);
    }
    for w in &c.writes {
        let before = p.fx.db.clone();
        let Some(got) = p.run(&w.text, &[Rewrites::ALL])? else {
            // The reference has run the write.
            seen.spent += 1;
            return Ok(());
        };
        if !w.faults && got == Got::Faulted {
            return Err(format!("`{}` faults on both sides\n{}", w.text, p.decls));
        }
        let refused = matches!(got, Got::Rejected(Reason::Violated { .. }));
        seen.refused[c.constraint] += usize::from(refused);
        seen.writes += usize::from(w.nested && p.fx.db != before);
        for t in STATE {
            p.run(t, &[Rewrites::ALL])
                .map_err(|m| format!("after `{}`: {m}", w.text))?;
        }
    }
    Ok(())
}

/// Returns how the engine and the reference differ on the case of `seed`, if they do.
fn differs(seed: u64, seen: &mut Seen) -> Option<String> {
    let c = case(seed, QUERIES, WRITES);
    let log = adtb_conformance::migrations(&format!("module app\n{}", c.decls))
        .unwrap_or_else(|e| panic!("the schema has no migrations: {e}\n{}", c.decls));
    let mut fx = Fixture::new(&c.decls);
    for w in &c.load {
        fx.ok(w);
    }
    process(&mut Sim::new(seed, Config::default()), |rt| {
        let db = open(rt, &log);
        write(&db, &c.load);
        let mut pair = Pair {
            fx,
            db: &db,
            decls: &c.decls,
        };
        let ran = agree(&mut pair, &c, seen);
        close(db);
        ran.err()
    })
}

#[test]
fn texts_that_repeat_a_call_equal_reference() {
    let mut seen = Seen::default();
    let mut found = Vec::new();
    let seeds = seeds_of(CASES);
    for seed in seeds.clone() {
        match panic::catch_unwind(AssertUnwindSafe(|| differs(seed, &mut seen))) {
            Ok(None) => {}
            Ok(Some(m)) => found.push(format!("seed {seed}: {m}")),
            Err(p) => found.push(format!("seed {seed} panics: {}", panic_message(&*p))),
        }
    }
    let shown = found[..found.len().min(SHOWN)].join("\n\n");
    let ran = seeds.end - seeds.start;
    assert!(
        found.is_empty(),
        "{} of {ran} seeds differ\n{shown}",
        found.len()
    );
    let cases = ran as usize;
    profile::assert_reached("queries that repeat a call", seen.queries, 2 * cases);
    profile::assert_reached("writes that repeat a call", seen.writes, cases.div_ceil(5));
    for (shape, n) in seen.refused.into_iter().enumerate() {
        let what = format!("refusals of the constraint of shape {shape}");
        profile::assert_reached(&what, n, cases / CONSTRAINTS);
    }
    let texts = cases * (QUERIES + WRITES);
    assert!(
        seen.spent * 100 <= texts,
        "{} of {texts} statements are refused for their size",
        seen.spent
    );
}

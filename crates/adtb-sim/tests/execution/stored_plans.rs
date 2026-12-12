//! A call of a registered query or transaction runs the programs of its `Current` row of
//! `catalog::plans`: it counts in `sys::query_stats` under the row `Current` at its admission,
//! and `explain analyze` of it runs the operators that row shows. Inserts, gathers, restarts,
//! migrations, quarantined indexes and plans of another release drawn in any order keep both; a
//! restart writes no row, and a migration, a quarantine or another release writes one naming why.

use std::collections::BTreeMap;

use adtb::testing::Plant;
use adtb::{CallOptions, Database, Log, OpenOptions, Registration, Value};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_testkit::Rng;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};

const FILE: &str = "app.adt";

const APP: &str = "module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add index (name) in users
";

const DROP: &str = "module app\ndrop index (name) in users\n";

const ADD: &str = "module app\nadd index (name) in users\n";

const BUNDLE: &str = "import app
query names () -> Set Text = from u in users select u.name
query named (n: Text) -> Set Text = from u in users where u.name == n select u.name
txn add (n: Text) -> Key users = transact
  let u = insert users { name: n }
  return key u
";

/// Each registered call: its name, ordinal, whether it writes, and its argument as text.
const CALLS: [(&str, u32, bool); 3] = [("names", 1, false), ("named", 2, false), ("add", 3, true)];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Call,
    Insert,
    Gather,
    Restart,
    Migration,
    Quarantine,
    /// A restart over plans another engine release made.
    Release,
}

const EVENTS: [Event; 7] = [
    Event::Call,
    Event::Insert,
    Event::Gather,
    Event::Restart,
    Event::Migration,
    Event::Quarantine,
    Event::Release,
];

/// What the walks reached, counted.
#[derive(Debug, Default)]
struct Reached {
    events: [usize; 7],
    /// The calls whose explain was compared with their row.
    explained: usize,
    /// Rows a migration wrote naming a changed plan.
    migrated: usize,
    /// Rows a quarantine or its clearing wrote naming a changed plan.
    quarantined: usize,
    /// Rows a gather superseded.
    gathered: usize,
    /// Rows an open over another release's plans wrote naming the release.
    released: usize,
}

struct Walk<'r> {
    rt: &'r SimRuntime,
    db: Option<Database<SimRuntime>>,
    log: Vec<&'static str>,
    /// Whether the schema has the index on `name`.
    indexed: bool,
    /// Whether that index is quarantined.
    marked: bool,
    names: u64,
    seed: u64,
}

/// Returns the options of an open, serving the bundle.
fn options() -> OpenOptions {
    let hash = super::tasks::version_hash(APP);
    let file = format!("bundle web-1.0 pins 1 ({hash}) edition \"2026-10\"\n{BUNDLE}");
    let bundle = Registration::bundle(file).expect("the bundle parses");
    OpenOptions {
        registrations: vec![bundle],
        ..open::options(2)
    }
}

impl Walk<'_> {
    fn db(&self) -> &Database<SimRuntime> {
        self.db.as_ref().expect("the database is open")
    }

    fn log(&self) -> Log {
        Log::new(self.log.iter().copied())
    }

    fn close(&mut self) {
        let db = self.db.take().expect("the database is open");
        db.close().expect("the database closes");
    }

    /// Returns the `Current` row of `catalog::plans` of `query`, its id and document, asserting
    /// it has exactly one.
    fn current(&self, query: &str) -> (String, String) {
        let rows = api::query(
            self.db(),
            &format!(
                "from p in catalog::plans where p.query.name == \"{query}\" and p.state == Current \
                 select {{ id: p.id, text: p.text, document: p.document }}"
            ),
        );
        let [row] = &rows[..] else {
            panic!(
                "seed {}: `{query}` has one Current row, not {rows:?}",
                self.seed
            );
        };
        let id = between(row, "id: ", ",");
        let document = between(row, "document: ", ", id: ");
        (id, document)
    }

    /// Returns the calls `sys::query_stats` counts of `query` under each row of
    /// `catalog::plans`.
    fn counted(&self, query: &str) -> BTreeMap<String, u64> {
        let rows = api::query(
            self.db(),
            &format!(
                "from s in sys::query_stats where match s.query | Some q -> q.value.name == \"{query}\" \
                 | None -> false select {{ plan: s.plan, calls: s.calls }}"
            ),
        );
        let mut out = BTreeMap::new();
        for r in &rows {
            let calls: u64 = between(r, "calls: ", ",")
                .parse()
                .expect("calls is a number");
            *out.entry(between(r, "plan: ", " }")).or_default() += calls;
        }
        out
    }

    fn argument(&mut self, writes: bool) -> Value {
        if writes {
            self.names += 1;
            Value::text(&format!("new{}", self.names))
        } else {
            Value::text("u1")
        }
    }

    /// Call `query`, asserting the call counts under the row `Current` once it is admitted,
    /// which is the one `Current` before it unless `replans` and, while the bundle is served at
    /// the version it pins, that its `explain analyze` runs that row's operators.
    fn call(
        &mut self,
        (query, ordinal, writes): (&str, u32, bool),
        replans: bool,
        reached: &mut Reached,
    ) {
        let seed = self.seed;
        let (plan, _) = self.current(query);
        let mut expected = self.counted(query);
        let args = if query == "names" {
            Vec::new()
        } else {
            vec![self.argument(writes)]
        };
        let calls = self
            .db()
            .registered("web-1.0")
            .expect("the bundle is served");
        calls
            .call(ordinal, &args, &CallOptions::default())
            .unwrap_or_else(|e| panic!("seed {seed}: `{query}` runs: {e:?}"));
        let (admitted, _) = self.current(query);
        if !replans {
            assert_eq!(
                plan, admitted,
                "seed {seed}: a call of `{query}` writes no row"
            );
        }
        *expected
            .entry(format!("Some {{ value: {admitted}"))
            .or_default() += 1;
        assert_eq!(
            expected,
            self.counted(query),
            "seed {seed}: a call of `{query}` counts under the row Current at its admission"
        );
        if self.log.len() > 1 {
            return;
        }
        let arg = if writes { "\"x\"" } else { "\"u1\"" };
        let args = if query == "names" { "" } else { arg };
        let explained = api::query(
            self.db(),
            &format!("explain analyze web-1.0::{query}({args})"),
        );
        let [explained] = &explained[..] else {
            panic!("seed {seed}: explain answers one row, not {explained:?}");
        };
        let (_, document) = self.current(query);
        assert_eq!(
            shape(&document),
            shape(&between(explained, "document: ", ", text: ")),
            "seed {seed}: explain analyze of `{query}` runs the operators of its Current row"
        );
        reached.explained += 1;
    }

    /// Run `event`, asserting what it does to the `Current` rows. Returns whether it ran: a
    /// write and a gather do not while the index is quarantined, and a quarantine does not while
    /// a migration has dropped the index.
    fn event(&mut self, event: Event, rng: &mut Rng, reached: &mut Reached) -> bool {
        let seed = self.seed;
        match event {
            Event::Call => {
                let calls = if self.marked { &CALLS[..2] } else { &CALLS[..] };
                self.call(*rng.pick(calls), false, reached);
            }
            Event::Insert => {
                if self.marked {
                    return false;
                }
                let n = rng.below(40) + 1;
                let rows: Vec<String> = (0..n)
                    .map(|_| {
                        self.names += 1;
                        format!("insert users {{ name: \"u{}\" }}", self.names)
                    })
                    .collect();
                api::results(self.db(), &rows.join("\n"));
            }
            Event::Gather => {
                if self.marked {
                    return false;
                }
                let before: Vec<_> = CALLS.iter().map(|c| self.current(c.0).0).collect();
                api::results(self.db(), "vacuum users");
                let after: Vec<_> = CALLS.iter().map(|c| self.current(c.0).0).collect();
                reached.gathered += before.iter().zip(&after).filter(|(b, a)| b != a).count();
            }
            Event::Restart => {
                let before: Vec<_> = CALLS.iter().map(|c| self.current(c.0)).collect();
                self.close();
                self.db = Some(open::opened(self.rt, FILE, &self.log(), &options()));
                let after: Vec<_> = CALLS.iter().map(|c| self.current(c.0)).collect();
                assert_eq!(before, after, "seed {seed}: a restart writes no row");
            }
            Event::Migration => {
                let (before, _) = self.current("named");
                self.close();
                self.log.push(if self.indexed { DROP } else { ADD });
                // A quarantined index already left `named` scanning, as dropping it does.
                let changes = !self.marked;
                self.indexed = !self.indexed;
                self.marked = false;
                self.db = Some(open::opened(self.rt, FILE, &self.log(), &options()));
                if changes {
                    self.replanned("named", &before, ("a migration", "plan"));
                    reached.migrated += 1;
                }
            }
            Event::Quarantine => {
                if !self.indexed {
                    return false;
                }
                let (before, _) = self.current("named");
                let t = self.db().testing();
                let index = t
                    .index("app::users", "index (name)")
                    .expect("the index exists");
                let mark = t.own_mark(index).expect("the index has a mark");
                let plant = if self.marked {
                    Plant::Unmark(mark)
                } else {
                    Plant::Mark(mark)
                };
                t.plant(plant).expect("the mark changes");
                self.marked = !self.marked;
                self.call(CALLS[1], true, reached);
                self.replanned("named", &before, ("a quarantine", "plan"));
                reached.quarantined += 1;
            }
            Event::Release => {
                let before: Vec<_> = CALLS.iter().map(|c| self.current(c.0).0).collect();
                let restamp = Plant::PlanRelease("0.0.0-other".into());
                self.db()
                    .testing()
                    .plant(restamp)
                    .expect("the rows take the release");
                self.close();
                self.db = Some(open::opened(self.rt, FILE, &self.log(), &options()));
                for (c, was) in CALLS.iter().zip(&before) {
                    self.replanned(
                        c.0,
                        was,
                        ("an open over another release's plans", "release"),
                    );
                    reached.released += 1;
                }
            }
        }
        true
    }

    /// Assert that `query`'s `Current` row is no longer `before` and names `why` it was
    /// replanned.
    fn replanned(&self, query: &str, before: &str, (by, why): (&str, &str)) {
        let (now, document) = self.current(query);
        assert_ne!(before, now, "seed {}: {by} replans `{query}`", self.seed);
        let named = format!(r#"\"replanned\": \"{why}\""#);
        assert!(
            document.contains(&named),
            "seed {}: the row {by} writes names `{why}`: {document}",
            self.seed
        );
    }
}

/// Returns the text of `row` after `from` up to the next `to`.
fn between(row: &str, from: &str, to: &str) -> String {
    let at = row
        .find(from)
        .unwrap_or_else(|| panic!("`{from}` in {row}"))
        + from.len();
    let rest = &row[at..];
    rest[..rest.find(to).unwrap_or(rest.len())].to_string()
}

/// Returns the plan document `document`, printed as a value, with its estimates, its actual
/// counts and every member after its root left out.
fn shape(document: &str) -> String {
    let at = document
        .find(r#"\"root\": "#)
        .expect("a document has a root");
    let mut root = &document[at..document.len() - 2];
    for after in [
        r#", \"replanned\""#,
        r#", \"change\""#,
        r#", \"constraints\""#,
    ] {
        if let Some(end) = root.find(after) {
            root = &root[..end];
        }
    }
    let mut out = String::new();
    let mut rest = root;
    while let Some(at) = rest.find(r#"\"estimate\": "#) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest
            .find(r#", \"children\""#)
            .expect("children follows estimate");
        rest = &rest[end..];
    }
    out.push_str(rest);
    let mut shaped = String::new();
    let mut rest = out.as_str();
    while let Some(at) = rest.find(r#", \"actual\": {"#) {
        shaped.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find('}').expect("actual closes");
        rest = &rest[end + 1..];
    }
    shaped.push_str(rest);
    shaped
}

#[test]
fn every_call_runs_the_plan_its_current_row_shows_across_drawn_events() {
    let mut reached = Reached::default();
    for seed in sweep(0..6) {
        let mut sim = Sim::new(seed, Config::default());
        let mut rng = Rng::new(0x5701_0000 + seed);
        run(&mut sim, |rt| {
            let mut walk = Walk {
                rt: &rt,
                db: None,
                log: vec![APP],
                indexed: true,
                marked: false,
                names: 0,
                seed,
            };
            walk.db = Some(open::opened(walk.rt, FILE, &walk.log(), &options()));
            let order = (0..EVENTS.len()).chain((0..24).map(|_| rng.below(7) as usize));
            for i in order.collect::<Vec<_>>() {
                if walk.event(EVENTS[i], &mut rng, &mut reached) {
                    reached.events[i] += 1;
                }
            }
            walk.close();
        });
    }
    for (event, count) in EVENTS.iter().zip(reached.events) {
        assert_reached(&format!("{event:?}"), count, 1);
    }
    assert_reached("an explained call", reached.explained, 1);
    assert_reached("a row a migration writes", reached.migrated, 1);
    assert_reached("a row a quarantine writes", reached.quarantined, 1);
    assert_reached("a row a gather supersedes", reached.gathered, 1);
    assert_reached("a row another release's plans owe", reached.released, 1);
}

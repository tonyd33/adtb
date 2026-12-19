//! A call of a registered query or transaction counts in `sys::query_stats` under a row of
//! `catalog::plans` that was `Current` during the call, the one `Current` before it unless a
//! replan ran beside it, and `explain analyze` of it runs the operators of its `Current` row.
//! Drawn in any order, inserts, gathers, restarts, migrations, quarantined indexes and plans of
//! another release keep both; a restart writes no row, a call in a transaction the client holds open
//! replans nothing, and a migration, a quarantine or another release writes a row naming why.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::testing::{Damage, Knobs, Plant};
use adtb::{
    CallOptions, ConflictOn, Database, Error, FatalReason, Log, OpenOptions, Registration,
    RetryReason, TxnCallOptions, TxnOptions, Value,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_testkit::Rng;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, draw_until, sweep};

use adtb_exec::test_world::sleep;

use super::tasks::wait_for;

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

/// Returns the options of an open, serving the bundle, with the background vacuum when
/// `vacuums`.
fn options(vacuums: bool) -> OpenOptions {
    let hash = super::tasks::version_hash(APP);
    let file = format!("bundle web-1.0 pins 1 ({hash}) edition \"2026-10\"\n{BUNDLE}");
    let bundle = Registration::bundle(file).expect("the bundle parses");
    let testing = if vacuums {
        Knobs::default()
    } else {
        Knobs::without_background_vacuum()
    };
    OpenOptions {
        registrations: vec![bundle],
        testing,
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

    fn current(&self, query: &str) -> (String, String) {
        current(self.db(), query, self.seed)
    }

    fn argument(&mut self, writes: bool) -> Value {
        if writes {
            self.names += 1;
            Value::text(&format!("new{}", self.names))
        } else {
            Value::text("u1")
        }
    }

    /// Call `query`, asserting the call counts under a row `Current` during it, which is the
    /// one `Current` before it unless `replans`, and, while the bundle is served at the version
    /// it pins, that its `explain analyze` runs the operators of its `Current` row.
    fn call(
        &mut self,
        (query, ordinal, writes): (&str, u32, bool),
        replans: bool,
        reached: &mut Reached,
    ) {
        let seed = self.seed;
        let args = if query == "names" {
            Vec::new()
        } else {
            vec![self.argument(writes)]
        };
        let moved = counted_call(self.db(), (query, ordinal), &args, seed);
        assert!(
            replans || !moved,
            "seed {seed}: a call of `{query}` writes no row"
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

    /// Call `query` in a transaction the client holds open, asserting the call and the commit
    /// succeed.
    fn call_in_txn(&self, (query, ordinal, _): (&str, u32, bool)) {
        let seed = self.seed;
        let calls = self
            .db()
            .registered("web-1.0")
            .expect("the bundle is served");
        let mut t = (self.db().begin(&TxnOptions::default()))
            .unwrap_or_else(|e| panic!("seed {seed}: a transaction begins: {e:?}"));
        t.call(
            &calls,
            ordinal,
            &[Value::text("u1")],
            &TxnCallOptions::default(),
        )
        .unwrap_or_else(|e| panic!("seed {seed}: `{query}` runs in a transaction: {e:?}"));
        t.commit(None)
            .unwrap_or_else(|e| panic!("seed {seed}: the transaction commits: {e:?}"));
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
                self.db = Some(open::opened(self.rt, FILE, &self.log(), &options(false)));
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
                self.db = Some(open::opened(self.rt, FILE, &self.log(), &options(false)));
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
                self.call_in_txn(CALLS[1]);
                assert_eq!(
                    before,
                    self.current("named").0,
                    "seed {seed}: a call in a transaction the client holds open does not replan"
                );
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
                self.db = Some(open::opened(self.rt, FILE, &self.log(), &options(false)));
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

    /// Assert that `query`'s `Current` row is no longer `before` and that a row of it written
    /// since names `why` it was replanned.
    fn replanned(&self, query: &str, before: &str, (by, why): (&str, &str)) {
        let (now, _) = self.current(query);
        assert_ne!(before, now, "seed {}: {by} replans `{query}`", self.seed);
        let rows = api::query(
            self.db(),
            &format!(
                "from p in catalog::plans where p.query.name == \"{query}\" \
                 select {{ document: p.document, id: p.id }}"
            ),
        );
        let named = format!(r#"\"replanned\": \"{why}\""#);
        let since = (key(before) + 1)..=key(&now);
        let written: Vec<&String> = (rows.iter())
            .filter(|r| since.contains(&key(&between(r, "id: ", " }"))))
            .collect();
        assert!(
            written.iter().any(|r| r.contains(&named)),
            "seed {}: a row {by} writes names `{why}`: {written:?}",
            self.seed
        );
    }
}

/// Returns the `Current` row of `catalog::plans` of `query` in `db`, its id and document,
/// asserting it has exactly one.
fn current(db: &Database<SimRuntime>, query: &str, seed: u64) -> (String, String) {
    let rows = api::query(
        db,
        &format!(
            "from p in catalog::plans where p.query.name == \"{query}\" and p.state == Current \
             select {{ document: p.document, id: p.id, text: p.text }}"
        ),
    );
    let [row] = &rows[..] else {
        panic!("seed {seed}: `{query}` has one Current row, not {rows:?}");
    };
    let id = between(row, "id: ", ",");
    let document = between(row, "document: ", ", id: ");
    (id, document)
}

/// Returns the number in a printed key of `catalog::plans`.
fn key(printed: &str) -> u64 {
    between(printed, "key(", ")")
        .parse()
        .expect("a key of catalog::plans is a number")
}

/// Returns the key of each row of `catalog::plans` of `query` in `db`, whatever its state.
fn rows_of(db: &Database<SimRuntime>, query: &str) -> BTreeSet<u64> {
    let rows = api::query(
        db,
        &format!("from p in catalog::plans where p.query.name == \"{query}\" select p.id"),
    );
    rows.iter().map(|r| key(r)).collect()
}

/// Returns the calls `sys::query_stats` counts of `query` in `db` under each row of
/// `catalog::plans`, by its key.
fn counted(db: &Database<SimRuntime>, query: &str) -> BTreeMap<u64, u64> {
    let rows = api::query(
        db,
        &format!(
            "from s in sys::query_stats where match s.query | Some q -> q.value.name == \"{query}\" \
             | None -> false select {{ calls: s.calls, plan: s.plan }}"
        ),
    );
    let mut out = BTreeMap::new();
    for r in &rows {
        let calls: u64 = between(r, "calls: ", ",")
            .parse()
            .expect("calls is a number");
        *out.entry(key(&between(r, "plan: ", " }"))).or_default() += calls;
    }
    out
}

/// Call `query`, the callable of `ordinal` of the bundle, with `args` in `db`, asserting that
/// `sys::query_stats` counts it once, under a row of `catalog::plans` of `query` from the one
/// `Current` before the call to the one `Current` after it, each `Current` at some moment of
/// the call. Returns whether those two differ.
fn counted_call(
    db: &Database<SimRuntime>,
    (query, ordinal): (&str, u32),
    args: &[Value],
    seed: u64,
) -> bool {
    let before = key(&current(db, query, seed).0);
    let was = counted(db, query);
    let calls = db.registered("web-1.0").expect("the bundle is served");
    calls
        .call(ordinal, args, &CallOptions::default())
        .unwrap_or_else(|e| panic!("seed {seed}: `{query}` runs: {e:?}"));
    let after = key(&current(db, query, seed).0);
    let now = counted(db, query);
    let grew: Vec<u64> = (now.iter())
        .filter(|(plan, n)| was.get(plan).copied().unwrap_or(0) != **n)
        .map(|(plan, _)| *plan)
        .collect();
    let [plan] = grew[..] else {
        panic!("seed {seed}: a call of `{query}` counts under one row, not {grew:?}");
    };
    assert_eq!(
        was.get(&plan).copied().unwrap_or(0) + 1,
        now[&plan],
        "seed {seed}: a call of `{query}` counts once"
    );
    let window: BTreeSet<u64> = rows_of(db, query).range(before..=after).copied().collect();
    assert!(
        window.contains(&plan),
        "seed {seed}: a call of `{query}` counts under row {plan}, not a row Current during it: \
         {window:?}"
    );
    before != after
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
fn a_call_counts_under_a_row_current_during_it_and_replans_name_why_across_drawn_events() {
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
            walk.db = Some(open::opened(walk.rt, FILE, &walk.log(), &options(false)));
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

/// What one search beside replans reached.
struct Beside {
    /// The calls during which their `Current` row changed.
    moved: usize,
    /// The rows the replans beside the calls wrote.
    replans: usize,
    /// The commits of replans or registrations another replan began beside.
    overlapped: usize,
}

/// Each call of `names` and `named`, run beside replans two at once (gathers from a thread of
/// their own and the background vacuum, and calls that find the index `named` probes quarantined
/// or cleared), counts under a row of `catalog::plans` that was `Current` during it, and once the
/// replans stop a call counts under its `Current` row.
#[test]
fn calls_beside_overlapping_replans_count_under_a_row_current_during_them() {
    let reached = Arc::new([const { AtomicUsize::new(0) }; 3]);
    let short = |reached: &[AtomicUsize; 3]| reached.iter().any(|r| r.load(Ordering::Relaxed) < 2);
    draw_until(sweep(0..2), 2..16, &mut |seed| {
        let config = Config {
            switch_rate: 0.3,
            ..Config::default()
        };
        let mut sim = Sim::new(seed, config);
        let into = reached.clone();
        run(&mut sim, move |rt| {
            let beside = beside_replans(&rt, seed);
            let counts = [beside.moved, beside.replans, beside.overlapped];
            for (r, n) in into.iter().zip(counts) {
                r.fetch_add(n, Ordering::Relaxed);
            }
        });
        short(&reached)
    });
    let [moved, replans, overlapped] = reached.each_ref().map(|r| r.load(Ordering::Relaxed));
    assert_reached("a call during which its Current row changed", moved, 2);
    assert_reached("a row a replan beside the calls wrote", replans, 2);
    assert_reached(
        "a replan begun beside another's pending commit",
        overlapped,
        2,
    );
}

/// Run one search of [`calls_beside_overlapping_replans_count_under_a_row_current_during_them`]
/// for `seed`.
fn beside_replans(rt: &SimRuntime, seed: u64) -> Beside {
    let db = open::opened(rt, FILE, &Log::new([APP]), &options(true));
    let first: Vec<u64> = (CALLS[..2].iter())
        .map(|c| key(&current(&db, c.0, seed).0))
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let (moved, calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut threads: Vec<_> = CALLS[..2]
        .iter()
        .map(|&(query, ordinal, _)| {
            let (db, moved) = (db.clone(), moved.clone());
            let (done, calls) = (done.clone(), calls.clone());
            let args = argument_of(query);
            rt.spawn(query, move || {
                while !done.load(Ordering::Acquire) {
                    if counted_call(&db, (query, ordinal), &args, seed) {
                        moved.fetch_add(1, Ordering::Relaxed);
                    }
                    calls.fetch_add(1, Ordering::Release);
                }
            })
        })
        .collect();
    let gatherer = {
        let (db, done, rt) = (db.clone(), done.clone(), rt.clone());
        rt.clone().spawn("gather", move || {
            let mut round = 0u64;
            while !done.load(Ordering::Acquire) {
                let rows: Vec<String> = (0..(round % 3 + 1) * 8)
                    .map(|n| format!("insert users {{ name: \"g{round}n{n}\" }}"))
                    .collect();
                for text in [rows.join("\n"), "vacuum users".to_string()] {
                    if let Err(e) = db.query_text(&text, &[], &CallOptions::default()) {
                        let what = "app::users index (name)".to_string();
                        let quarantined = Error::Fatal {
                            reason: FatalReason::Quarantined { what },
                        };
                        if let Error::Retry {
                            reason: RetryReason::Serialization { on, .. },
                        } = &e
                        {
                            let plans = ConflictOn::Relation("catalog::plans.Plan".into());
                            assert_eq!(&plans, on, "seed {seed}: `{text}` replans");
                        } else {
                            assert_eq!(quarantined, e, "seed {seed}: `{text}` meets the mark");
                        }
                    }
                }
                round += 1;
                // Sim time stands still while this thread runs without parking, and a caller
                // waiting on a timer wakes only as it moves.
                sleep(&rt, Duration::from_millis(1));
            }
        })
    };
    threads.push(gatherer);
    let t = db.testing();
    let index = t
        .index("app::users", "index (name)")
        .expect("the index exists");
    let mark = t.own_mark(index).expect("the index has a mark");
    let some_calls = || {
        let from = calls.load(Ordering::Acquire);
        wait_for(rt, || calls.load(Ordering::Acquire) >= from + 2);
    };
    for _ in 0..2 {
        some_calls();
        t.plant(Plant::Mark(mark)).expect("the index is marked");
        some_calls();
        t.plant(Plant::Unmark(mark)).expect("the mark clears");
    }
    some_calls();
    done.store(true, Ordering::Release);
    for thread in threads {
        rt.join(thread);
    }
    for &(query, ordinal, _) in &CALLS[..2] {
        let args = argument_of(query);
        let settled = (0..8).any(|_| !counted_call(&db, (query, ordinal), &args, seed));
        assert!(
            settled,
            "seed {seed}: a call of `{query}` ran with no replan beside it"
        );
    }
    let mut replans = 0;
    for (c, first) in CALLS[..2].iter().zip(first) {
        replans += rows_of(&db, c.0).range(first + 1..).count();
    }
    let overlapped = usize::try_from(t.replans_beside()).unwrap_or(usize::MAX);
    db.close().expect("the database closes");
    Beside {
        moved: moved.load(Ordering::Relaxed),
        replans,
        overlapped,
    }
}

/// Returns the arguments of a call of `query`, `names` or `named`.
fn argument_of(query: &str) -> Vec<Value> {
    if query == "names" {
        Vec::new()
    } else {
        vec![Value::text("u1")]
    }
}

#[test]
fn a_registered_call_meeting_an_unreadable_commit_log_page_fails_as_storage() {
    let mut sim = Sim::new(3, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options(false));
        api::results(&db, "insert users { name: \"u1\" }");
        let t = db.testing();
        let log = t.commit_log();
        let page = *log.status().values().next_back().expect("a status page");
        let refuse = Plant::Refuse {
            page,
            damage: Damage::Unreadable,
        };
        db.testing().plant(refuse).expect("planted");
        let storage = |detail: String| Error::Fatal {
            reason: FatalReason::Storage { detail },
        };
        let detail = format!("page {} is unreadable", page.get());
        let unreadable = storage(detail.clone());
        assert_eq!(Some(unreadable.clone()), db.verify(None).err());
        let calls = db.registered("web-1.0").expect("the bundle is served");
        let opts = CallOptions::default();
        let got: Vec<_> = (CALLS.iter())
            .map(|&(_, ordinal, writes)| {
                let args = if writes || ordinal == 2 {
                    vec![Value::text("u2")]
                } else {
                    Vec::new()
                };
                calls.call(ordinal, &args, &opts).err()
            })
            .collect();
        let reads_no_version = None;
        assert_eq!(
            vec![Some(unreadable.clone()), reads_no_version, Some(unreadable)],
            got,
            "names, named u2, add"
        );
        let refused = (t.commit_log_damage(), t.probe().marks());
        assert_eq!(
            (None, BTreeSet::new()),
            refused,
            "nothing is refused or marked"
        );
        let unwritten = storage(format!(
            "the windows of sys::query_windows were not written: {detail}"
        ));
        assert_eq!(Err(unwritten), db.close(), "the close");
    });
}

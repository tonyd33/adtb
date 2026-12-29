mod model;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::testing::{Knobs, Limits};
use adtb::{
    CallOptions, Database, DynRows, Error, Log, RejectReason, TxnCallOptions, TxnOptions, Value,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::open;
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, share, sweep};
use adtb_testkit::search::Files;

use model::{Got, M, Read, Refusal, State, Stmt, Txn, Write};

const FILE: &str = "overlap.adt";
const SEEDS: Range<u64> = 0..18;
/// The rounds of one database: writes alone, then a few clients at once.
const ROUNDS: usize = 24;
const WRITES_ALONE: usize = 3;
/// The limit of a call that has one, which a wait for another writer passes.
const LIMIT: Duration = Duration::from_micros(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Interactive,
    /// One text the engine commits, running it again when it fails to serialize.
    Text,
    ReadOnly,
    Deferrable,
}

/// A transaction as drawn, before it runs.
struct Plan {
    kind: Kind,
    /// The statements of each call, and whether the call has a limit it may pass.
    calls: Vec<(Vec<Stmt>, bool)>,
    rolls_back: bool,
    pause: u64,
}

/// A round of two clients, one of which learns a fact and logs it, and the other counts what is
/// logged and changes a fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pair {
    /// Facts of the rows held.
    Held,
    /// The id in focus names no row of `ms`: the first client may learn that by a refusal, and the
    /// second inserts a row there.
    Free,
}

/// A generator of statements over few rows, most of them over one id, team and `w`.
#[derive(Clone)]
struct Draw {
    r: Rng,
    focus: (i64, i64, i64),
    pair: Option<Pair>,
}

impl Draw {
    fn new(mut r: Rng) -> Draw {
        let focus = (id(&mut r), team(&mut r), w(&mut r));
        let pair = match r.below(6) {
            0 => None,
            1 | 2 => Some(Pair::Held),
            _ => Some(Pair::Free),
        };
        Draw { r, focus, pair }
    }

    fn near(&mut self, focus: i64, any: fn(&mut Rng) -> i64) -> i64 {
        if self.r.below(if self.pair.is_some() { 4 } else { 2 }) > 0 {
            focus
        } else {
            any(&mut self.r)
        }
    }

    fn id(&mut self) -> i64 {
        self.near(self.focus.0, id)
    }

    fn team(&mut self) -> i64 {
        self.near(self.focus.1, team)
    }

    fn w(&mut self) -> i64 {
        self.near(self.focus.2, w)
    }

    fn read(&mut self) -> Read {
        let lo = self.w();
        let hi = lo + 1 + self.r.below(3) as i64;
        match self.r.below(16) {
            0 => Read::All,
            1 => Read::Point(self.id()),
            2 => Read::Ctor(self.r.below(3) as i64),
            3 => Read::Range(lo, hi),
            4 => Read::RangeAct(lo, hi),
            5 => Read::Counts,
            6 => Read::Without,
            7 => Read::Least,
            8 => Read::Paths,
            9 => Read::Teams,
            10 => Read::Rs,
            11 => Read::Most(self.team()),
            12 => Read::ActOrGone,
            13 => Read::Has(self.w()),
            14 => Read::Logged(self.team()),
            _ => Read::CapOf(self.team()),
        }
    }

    fn write(&mut self) -> Write {
        let (id, team, w, ctor) = (self.id(), self.team(), self.w(), self.r.below(3) as i64);
        let hi = w + 1 + self.r.below(3) as i64;
        match self.r.below(26) {
            0..=3 => Write::Insert { ctor, id, team, w },
            4 => Write::Bump(w, hi),
            5 => Write::BumpTeam(team),
            6 | 7 => Write::Retag(id, ctor),
            8 => Write::RetagRange(w, hi, ctor),
            9 | 10 => Write::Delete(id),
            11 => Write::DeleteIdle(team),
            12 => Write::DeleteTeam(team),
            13 => Write::InsertTeam(team, 1 + self.r.below(3) as i64),
            14 => Write::SetCap(team, self.r.below(4) as i64),
            15 => Write::CapToCount(team),
            16 => Write::Refer {
                id,
                m: self.id(),
                own: self.id(),
            },
            17 => Write::DeleteRef(id),
            18 => Write::InsertCount { id, team },
            19 => Write::InsertIfRoom { id, team, w },
            20 => Write::Upsert { id, team, w },
            21 => Write::InsertOrSkip { id, team, w },
            22 => Write::ReferLeast(id),
            23 => Write::UpsertTeam(team, 1 + self.r.below(2) as i64),
            24 => match self.r.below(2) {
                0 => Write::Share(team),
                _ => Write::Log(team),
            },
            _ => Write::Swap(id, self.id()),
        }
    }

    fn stmt(&mut self, reads_only: bool) -> Stmt {
        if reads_only || self.r.below(5) < 2 {
            Stmt::Read(self.read())
        } else {
            Stmt::Write(self.write())
        }
    }

    /// Returns a write that may be refused, or that finds free what another client may take.
    fn learns(&mut self) -> Write {
        let (id, team, w, ctor) = (self.id(), self.team(), self.w(), self.r.below(3) as i64);
        match self.r.below(8) {
            0..=2 => Write::Insert { ctor, id, team, w },
            3 => Write::InsertTeam(team, self.r.below(4) as i64),
            4 => Write::Refer {
                id,
                m: self.id(),
                own: self.id(),
            },
            5 => Write::Swap(self.id(), id),
            6 => Write::Share(team),
            _ => self.write(),
        }
    }

    /// Returns a write that takes or frees what another client may learn of.
    fn changes(&mut self) -> Write {
        let (id, team, w, ctor) = (self.id(), self.team(), self.w(), self.r.below(3) as i64);
        match self.r.below(8) {
            0 | 1 => Write::Delete(id),
            2 => Write::DeleteTeam(team),
            3 | 4 => Write::Insert { ctor, id, team, w },
            5 => Write::Retag(id, ctor),
            6 => Write::SetCap(team, self.r.below(4) as i64),
            _ => self.write(),
        }
    }

    /// Returns what a client of a pair calls: the first learns, by a text of one item or more that
    /// may be refused, and logs it, and the second counts what is logged and changes.
    fn half(&mut self, pair: Pair, client: usize) -> Plan {
        let inserts = Write::Insert {
            ctor: self.r.below(3) as i64,
            id: self.focus.0,
            team: 1 + self.r.below(4) as i64,
            w: self.w(),
        };
        let free = pair == Pair::Free && self.r.below(4) > 0;
        let mut writes: Vec<Stmt> = free.then_some(Stmt::Write(inserts)).into_iter().collect();
        if client == 0 {
            let more = 0..3 - self.r.below(3) - u64::from(free);
            writes.extend(more.map(|_| Stmt::Write(self.learns())));
        } else if !free {
            writes.push(Stmt::Write(self.changes()));
        }
        let mark = match client {
            0 => Stmt::Write(Write::Log(1)),
            _ => Stmt::Read(Read::Logged(1)),
        };
        let limited = self.r.below(8) == 0;
        let mut calls = vec![(writes, limited), (vec![mark], false)];
        if client == 1 {
            calls.reverse();
        }
        Plan {
            kind: Kind::Interactive,
            calls,
            rolls_back: false,
            pause: self.r.below(3),
        }
    }

    /// Returns a transaction of client `client`.
    fn plan(&mut self, client: usize) -> Plan {
        if let Some(pair) = self.pair {
            return self.half(pair, client);
        }
        let kind = match self.r.below(10) {
            0..=6 => Kind::Interactive,
            7 => Kind::Text,
            8 => Kind::ReadOnly,
            _ => Kind::Deferrable,
        };
        let reads_only = matches!(kind, Kind::ReadOnly | Kind::Deferrable);
        let mut calls: Vec<(Vec<Stmt>, bool)> = (0..=self.r.below(3))
            .map(|_| {
                let stmts = (0..=self.r.below(5) / 4).map(|_| self.stmt(reads_only));
                (stmts.collect(), self.r.below(8) == 0)
            })
            .collect();
        // A client that counts what another logs comes before it, so a fact that one learned and
        // the first changed unseen leaves no order.
        if self.r.below(4) > 0 {
            if client % 2 == 1 {
                let at = self.r.below(calls.len() as u64 + 1) as usize;
                calls.insert(at, (vec![Stmt::Read(Read::Logged(1))], false));
            } else if !reads_only {
                calls.push((vec![Stmt::Write(Write::Log(1))], false));
            }
        }
        Plan {
            kind,
            calls,
            rolls_back: self.r.below(12) == 0,
            pause: self.r.below(3),
        }
    }
}

fn id(r: &mut Rng) -> i64 {
    1 + r.below(5) as i64
}

fn team(r: &mut Rng) -> i64 {
    1 + r.below(3) as i64
}

fn w(r: &mut Rng) -> i64 {
    r.below(6) as i64
}

fn ints(v: &Value, out: &mut Vec<i64>) {
    match v {
        Value::Int(n) => out.push(*n),
        Value::Record(fields) => fields.iter().for_each(|f| ints(f, out)),
        v => panic!("a read gives integers alone: {v:?}"),
    }
}

fn rows(given: DynRows) -> BTreeSet<Vec<i64>> {
    given
        .map(|row| {
            let mut out = Vec::new();
            ints(&row.expect("a row of a result"), &mut out);
            out
        })
        .collect()
}

fn text(stmts: &[Stmt]) -> String {
    let texts: Vec<String> = stmts.iter().map(Stmt::text).collect();
    texts.join("\n")
}

/// Returns what a call that failed with `e` got, `None` for a serialization failure.
fn refused(e: Error, limited: bool) -> Option<Got> {
    if e.is_serialization() {
        return None;
    }
    let reason = match e {
        Error::Rejected { reason } => reason,
        e => panic!("a call fails otherwise: {e:?}"),
    };
    Some(match reason {
        RejectReason::KeyViolation { relation, key } => {
            let digits: String = key.chars().filter(char::is_ascii_digit).collect();
            let key = digits.parse().expect("a key holds one integer");
            Got::Refused(Refusal::Violated(format!("{relation}.key"), Some(key)))
        }
        RejectReason::Violated { constraint, .. } => {
            Got::Refused(Refusal::Violated(constraint, None))
        }
        RejectReason::Faulted { fault } => Got::Refused(Refusal::Fault(fault.name().to_owned())),
        RejectReason::StatementLimit { .. } if limited => Got::Stopped,
        e => panic!("a call is refused otherwise: {e:?}"),
    })
}

/// How often each thing the search is for came about.
#[derive(Debug, Default)]
struct Tally(BTreeMap<String, usize>);

impl Tally {
    fn add(&mut self, what: impl Into<String>, n: usize) {
        *self.0.entry(what.into()).or_default() += n;
    }

    fn of(&self, what: &str) -> usize {
        self.0.get(what).copied().unwrap_or(0)
    }

    fn committed(&mut self, kind: Kind, calls: &[(Vec<Stmt>, Got)]) {
        self.add(format!("committed {kind:?}"), 1);
        for (stmts, got) in calls {
            match got {
                Got::Refused(Refusal::Fault(name) | Refusal::Violated(name, _)) => {
                    let of = if name.starts_with("app::rs.") {
                        "app::rs"
                    } else {
                        name
                    };
                    self.add(format!("went on after {of}"), 1);
                }
                Got::Stopped => self.add("went on after a limit", 1),
                Got::Rows(_) => {
                    for s in stmts {
                        let shown = format!("{s:?}");
                        let name = shown.split(['{', '(', ')', ' ']).filter(|s| !s.is_empty());
                        self.add(name.take(2).collect::<Vec<_>>().join(" "), 1);
                    }
                }
            }
        }
    }
}

/// What the clients of one history share.
struct History {
    db: Database<SimRuntime>,
    clock: AtomicU64,
    txns: Mutex<Vec<Txn>>,
    tally: Mutex<Tally>,
}

impl History {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst)
    }

    fn tally(&self) -> std::sync::MutexGuard<'_, Tally> {
        self.tally.lock().expect("no client panics as it counts")
    }

    /// Run `plan`. Returns what each call got once it committed.
    fn run(&self, rt: &SimRuntime, plan: Plan) -> Option<Vec<(Vec<Stmt>, Got)>> {
        self.tally().add("attempts", 1);
        let failed = || {
            self.tally().add("serialization failures", 1);
            assert_ne!(
                Kind::Deferrable,
                plan.kind,
                "a deferrable reader never fails"
            );
        };
        if plan.kind == Kind::Text {
            let stmts: Vec<Stmt> = plan.calls.into_iter().flat_map(|c| c.0).collect();
            let options = CallOptions::default();
            return match self.db.query_text(&text(&stmts), &[], &options) {
                Ok(done) => {
                    let again = done.attempts as usize - 1;
                    self.tally().add("attempts", again);
                    self.tally().add("serialization failures", again);
                    let got = Got::Rows(done.items.into_iter().map(rows).collect());
                    Some(vec![(stmts, got)])
                }
                Err(e) => {
                    if refused(e, false).is_none() {
                        failed();
                    }
                    None
                }
            };
        }
        let mut tx = (self.db)
            .begin(&TxnOptions {
                read_only: matches!(plan.kind, Kind::ReadOnly | Kind::Deferrable),
                deferrable: plan.kind == Kind::Deferrable,
                ..TxnOptions::default()
            })
            .expect("a transaction begins");
        let mut calls = Vec::new();
        for (stmts, limited) in plan.calls {
            let options = TxnCallOptions {
                limit: limited.then_some(LIMIT),
                ..TxnCallOptions::default()
            };
            let got = match tx.query_text(&text(&stmts), &[], &options) {
                Ok(given) => Got::Rows(given.into_iter().map(rows).collect()),
                Err(e) => match refused(e, limited) {
                    Some(got) => got,
                    None => {
                        failed();
                        return None;
                    }
                },
            };
            calls.push((stmts, got));
            rt.yield_now();
        }
        if plan.rolls_back {
            tx.rollback().expect("a rollback");
            return None;
        }
        if let Err(e) = tx.commit(None) {
            assert!(e.is_serialization(), "{e:?}");
            failed();
            return None;
        }
        Some(calls)
    }

    fn client(&self, rt: &SimRuntime, client: usize, mut draw: Draw) {
        let txns = if draw.pair.is_some() {
            1
        } else {
            1 + draw.r.below(2) as usize
        };
        for i in 0..txns {
            let plan = draw.plan(client);
            for _ in 0..plan.pause {
                rt.yield_now();
            }
            let kind = plan.kind;
            let from = self.tick();
            let calls = self.run(rt, plan);
            let to = self.tick();
            if let Some(calls) = calls {
                self.tally().committed(kind, &calls);
                let txn = Txn {
                    id: client * 2 + i,
                    from,
                    to,
                    calls,
                };
                self.txns.lock().expect("no client panics").push(txn);
            }
        }
    }

    /// Returns every row.
    fn state(&self) -> State {
        let read = |r: Read| {
            let options = CallOptions::default();
            let given = self.db.query_text(&Stmt::Read(r).text(), &[], &options);
            rows(given.expect("a read alone").items.remove(0))
        };
        let logged = (1..=3).map(|who| (who, read(Read::Logged(who))));
        State {
            teams: read(Read::Teams).iter().map(|v| (v[0], v[1])).collect(),
            ms: (read(Read::All).iter())
                .map(|v| M {
                    id: v[0],
                    ctor: v[1],
                    team: v[2],
                    w: v[3],
                    why: v[4],
                })
                .collect(),
            rs: read(Read::Rs).iter().map(|v| (v[0], v[1], v[2])).collect(),
            ls: (logged.map(|(who, n)| (who, n.first().expect("a count")[0])))
                .filter(|l| l.1 > 0)
                .collect(),
        }
    }
}

/// Returns the files of a new database of the schema, created once.
fn created() -> Files {
    static CREATED: OnceLock<Files> = OnceLock::new();
    let create = || {
        let mut sim = Sim::new(0, Config::default());
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new([model::SCHEMA]), &open::options(1));
            db.close().expect("a close");
        });
        sim.files()
    };
    CREATED.get_or_init(create).clone()
}

/// Run a few drawn writes alone from `state`, each judged by the model. Returns the rows left.
fn fill(db: &Database<SimRuntime>, draw: &mut Draw, mut state: State) -> State {
    let mut writes = vec![Write::InsertTeam(draw.team(), 1 + draw.r.below(3) as i64)];
    writes.extend((0..WRITES_ALONE).map(|_| draw.write()));
    for w in writes {
        let stmts = [Stmt::Write(w)];
        let (next, would) = model::call(&state, &stmts);
        let got = match db.query_text(&text(&stmts), &[], &CallOptions::default()) {
            Ok(_) => Got::Rows(vec![]),
            Err(e) => refused(e, false).expect("a write alone is serializable"),
        };
        assert_eq!(would, got, "{stmts:?} on {state:?}");
        state = next;
    }
    state
}

/// Run a round of clients from `start`. Returns the rows left, or the round when no serial order
/// explains it.
fn round(
    h: &Arc<History>,
    rt: &SimRuntime,
    draw: &mut Draw,
    start: &State,
) -> Result<State, String> {
    let clients = if draw.pair.is_some() {
        2
    } else {
        2 + draw.r.below(3) as usize
    };
    let clients: Vec<_> = (0..clients)
        .map(|c| {
            let r = Rng::new(draw.r.next_u64());
            let (h, rt2, own) = (h.clone(), rt.clone(), Draw { r, ..*draw });
            rt.spawn("client", move || h.client(&rt2, c, own))
        })
        .collect();
    clients.into_iter().for_each(|c| rt.join(c));
    let end = h.state();
    let mut txns = std::mem::take(&mut *h.txns.lock().expect("no client panicked"));
    txns.sort_by_key(|t| t.to);
    h.tally().add("rounds", 1);
    let Some(order) = model::serial_order(&txns, start, &end) else {
        let shown: Vec<String> = txns.iter().map(|t| format!("{t:?}")).collect();
        return Err(format!(
            "from {start:?} to {end:?}\n  {}",
            shown.join("\n  ")
        ));
    };
    let answered = txns.iter().map(|t| t.id);
    let other = usize::from(!order.into_iter().eq(answered));
    h.tally().add("orders other than of the answers", other);
    Ok(end)
}

/// Run the rounds drawn from `seed`, adding to `tally` what came about. Returns those no serial
/// order explains.
fn history(seed: u64, tally: &mut Tally) -> Vec<String> {
    let config = Config {
        switch_rate: [0.0, 0.1, 0.3][seed as usize % 3],
        ..Config::default()
    };
    let mut options = open::options(2);
    if seed % 4 == 3 {
        options.testing = Knobs::default().with_limits(Limits {
            tuples_per_page: 1,
            pages_per_heap: 1,
            ranges_per_index: 1,
            total: 8,
        });
    }
    let mut sim = Sim::with_files(seed, config, created());
    let (unordered, counted) = process::run(&mut sim, |rt| {
        let mut r = Rng::new(seed);
        let h = Arc::new(History {
            db: open::opened(&rt, FILE, &Log::new([model::SCHEMA]), &options),
            clock: AtomicU64::new(0),
            txns: Mutex::default(),
            tally: Mutex::default(),
        });
        let mut unordered = Vec::new();
        let mut state = State::default();
        for n in 0..ROUNDS {
            let mut draw = Draw::new(Rng::new(r.next_u64()));
            let start = fill(&h.db, &mut draw, state);
            if draw.pair == Some(Pair::Free) {
                let free = |id: &i64| start.ms.iter().all(|m| m.id != *id);
                draw.focus.0 = (1..).find(free).expect("few ids are held");
            }
            state = match round(&h, &rt, &mut draw, &start) {
                Ok(end) => end,
                Err(shown) => {
                    unordered.push(format!("seed {seed} round {n}: {shown}"));
                    h.state()
                }
            };
        }
        let findings = h.db.verify(None).expect("a verify").count();
        assert_eq!(0, findings, "seed {seed}: verify finds nothing");
        let h = Arc::into_inner(h).expect("the clients ended");
        h.db.close().expect("a close");
        (unordered, h.tally)
    });
    for (what, n) in counted.into_inner().expect("no client panicked").0 {
        tally.add(what, n);
    }
    unordered
}

/// The fewest of each thing a default run reaches, half of what it does.
const FLOORS: &[(&str, usize)] = &[
    ("committed Deferrable", 15),
    ("committed Interactive", 382),
    ("committed ReadOnly", 16),
    ("committed Text", 9),
    ("orders other than of the answers", 59),
    ("serialization failures", 74),
    ("went on after DivisionByZero", 13),
    ("went on after NoSuchRow", 2),
    ("went on after a limit", 3),
    ("went on after app::full", 20),
    ("went on after app::ms.key", 66),
    ("went on after app::ms.team", 63),
    ("went on after app::ms.unique(w) in Act", 3),
    ("went on after app::pair", 2),
    ("went on after app::teams.key", 33),
    ("Read Range", 11),
    ("Read RangeAct", 7),
    ("Read Counts", 7),
    ("Read Without", 5),
    ("Read Least", 8),
    ("Read Paths", 7),
    ("Write Bump", 2),
    ("Write DeleteTeam", 18),
    ("Write InsertIfRoom", 1),
    ("Write InsertOrSkip", 2),
    ("Write Insert", 57),
    ("Write Refer", 19),
    ("Write Retag", 19),
    ("Write RetagRange", 5),
    ("Write Swap", 9),
    ("Write Upsert", 4),
    ("went on after app::rs", 1),
];

#[test]
fn overlapping_transactions_that_go_on_after_refusals_have_a_serial_order() {
    let mut tally = Tally::default();
    let mut unordered = Vec::new();
    for seed in sweep(SEEDS) {
        unordered.extend(history(seed, &mut tally));
    }
    println!("{tally:#?}");
    assert!(
        unordered.is_empty(),
        "{} rounds without a serial order:\n{}",
        unordered.len(),
        unordered.join("\n")
    );
    for &(what, floor) in FLOORS {
        assert_reached(what, tally.of(what), share(SEEDS, floor));
    }
}

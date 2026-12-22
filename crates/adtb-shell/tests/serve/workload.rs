//! A list-append workload over the wire against `adtb serve`, which the test kills with SIGKILL
//! and pauses with SIGSTOP at drawn points, restarting it after each kill, checked by the
//! isolation checker.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use adtb::runtime::Addr;
use adtb_client::{Class, Client, Error, Options};
use adtb_lang::ids::engine_ctor::REJECT_TRANSACTION_EXPIRED;
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::Rng;
use adtb_testkit::isolation::{Op, Outcome, Txn, check};
use adtb_testkit::profile;
use adtb_testkit::scratch::Scratch;
use adtb_wire::wire::{Begin, CallOptions, Commit, Kind, Value};

use crate::served::{Served, arg, create, signal};

const SCHEMA: &str = "module elle
add module elle
add type Elem = { id: Key elems, k: I64, pos: I64, e: I64 }
add relation elems : Elem key id generate sequence unique (k, e) unique (k, pos)
";

/// The file's `IdleLimit`, which a pause past it outlasts.
const IDLE: Duration = Duration::from_millis(300);

const KEYS: i64 = 3;
const CLIENTS: usize = 3;
/// The server lifetimes of one seed, each ended by a SIGKILL.
const ROUNDS: usize = 4;

/// Where a round's SIGKILL lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kill {
    /// Between a client sending Commit and reading its answer.
    InCommit,
    /// Between a client sending a call and reading its answer.
    InCall,
    /// With no request in flight.
    Between,
}

/// What the run reached, for its floors.
#[derive(Debug, Default)]
struct Reached {
    kills: BTreeMap<String, u64>,
    pauses_past_idle: u64,
    pauses_in_flight: u64,
    expired: u64,
    committed: u64,
    in_doubt: u64,
}

/// A client's connection and the transaction it has open.
struct Conn {
    client: Client<OsRuntime>,
    open: Option<(u64, Vec<Op>)>,
}

/// One seed's database, server and clients, and the history they record.
struct Run<'a> {
    rng: Rng,
    rt: OsRuntime,
    dir: &'a Scratch,
    db: &'a Path,
    seed: u64,
    served: Option<Served>,
    conns: Vec<Conn>,
    history: Vec<Txn>,
    next_elem: i64,
    reached: Reached,
}

fn append_text(k: i64, e: i64) -> String {
    format!("insert elems {{ k: {k}, pos: count(x for x in elems where x.k == {k}), e: {e} }}")
}

fn read_text(k: i64) -> String {
    format!("from x in elems where x.k == {k} select {{ pos: x.pos, e: x.e }}")
}

/// Returns the list of a read's rows, `{ pos, e }` records, ordered by `pos`.
fn list(reply: &adtb_client::Reply) -> Vec<i64> {
    let mut rows = Vec::new();
    for r in &reply.results {
        let ty = r.described().expect("a result type").expect("it reads").ty;
        for v in r.elements(&ty).expect("rows read") {
            let Value::Record(fs) = v else {
                panic!("a row is a record: {v:?}")
            };
            let [Value::Int(pos), Value::Int(e)] = fs.as_slice() else {
                panic!("a row is {{ pos, e }}: {fs:?}")
            };
            rows.push((*pos, *e));
        }
    }
    rows.sort_unstable();
    rows.into_iter().map(|(_, e)| e).collect()
}

/// Returns whether `e` is a server's answer that ends the transaction as not committed, and
/// whether it is `TransactionExpired`.
fn refused(e: &Error) -> Option<bool> {
    match e {
        Error::Server(f) => {
            Some(f.class == Class::Rejected && f.reason == REJECT_TRANSACTION_EXPIRED.raw())
        }
        _ => None,
    }
}

impl Run<'_> {
    fn start(&mut self) {
        let err = self.dir.join(format!("serve-{}.err", self.history.len()));
        let served = Served::start(
            self.db,
            &["--unix", arg(&self.dir.socket("db.sock"))],
            1,
            &err,
        )
        .unwrap_or_else(|(s, err)| panic!("seed {}: adtb serve exits {s}: {err}", self.seed));
        let addr = Addr::Unix(self.dir.socket("db.sock"));
        self.conns = (0..CLIENTS)
            .map(|_| Conn {
                client: Client::connect(&self.rt, &addr, &Options::peer("owner", None))
                    .unwrap_or_else(|e| panic!("seed {}: a client connects: {e}", self.seed)),
                open: None,
            })
            .collect();
        self.served = Some(served);
    }

    fn pid(&self) -> u32 {
        self.served.as_ref().expect("a server runs").pid()
    }

    fn record(&mut self, outcome: Outcome, ops: Vec<Op>) {
        match outcome {
            Outcome::Committed => self.reached.committed += 1,
            Outcome::InDoubt => self.reached.in_doubt += 1,
            Outcome::Aborted => {}
        }
        let id = self.history.len() as u64;
        self.history.push(Txn::new(id, outcome, ops));
    }

    /// End client `c`'s transaction as not committed, rolling it back on the server.
    fn abandon(&mut self, c: usize, expired: bool) {
        let (txn, ops) = self.conns[c].open.take().expect("a transaction is open");
        self.reached.expired += u64::from(expired);
        match self.conns[c].client.rollback(txn) {
            Ok(_) | Err(Error::Server(_)) => {}
            Err(e) => panic!("seed {}: a rollback is answered: {e}", self.seed),
        }
        self.record(Outcome::Aborted, ops);
    }

    /// Run one step of client `c`: begin, append, read or commit.
    fn step(&mut self, c: usize) {
        let Some((txn, _)) = &self.conns[c].open else {
            let txn = (self.conns[c].client.begin(&Begin::default()))
                .unwrap_or_else(|e| panic!("seed {}: a Begin is answered: {e}", self.seed));
            self.conns[c].open = Some((txn, Vec::new()));
            return;
        };
        let txn = *txn;
        let k = self.rng.below(KEYS as u64) as i64;
        let (text, op) = match self.rng.below(10) {
            0..=1 => return self.commit(c, None),
            2..=5 => {
                self.next_elem += 1;
                let e = self.next_elem;
                (append_text(k, e), Op::Append { key: k, elem: e })
            }
            _ => (
                read_text(k),
                Op::Read {
                    key: k,
                    list: Vec::new(),
                },
            ),
        };
        let options = CallOptions {
            txn: Some(txn),
            ..CallOptions::default()
        };
        let in_flight = self.rng.below(8) == 0;
        let stream = (self.conns[c].client.send_text(&text, Vec::new(), options))
            .unwrap_or_else(|e| panic!("seed {}: a call is sent: {e}", self.seed));
        if in_flight {
            self.pause(Duration::from_millis(50));
            self.reached.pauses_in_flight += 1;
        }
        match self.conns[c].client.reply(stream) {
            Ok(reply) => {
                let op = match op {
                    Op::Read { key, .. } => Op::Read {
                        key,
                        list: list(&reply),
                    },
                    append => append,
                };
                self.conns[c].open.as_mut().expect("open").1.push(op);
            }
            Err(e) => match refused(&e) {
                Some(expired) => self.abandon(c, expired),
                None => panic!("seed {}: a call is answered: {e}", self.seed),
            },
        }
    }

    /// Commit client `c`'s transaction; when `kill`, kill the server after sending Commit and
    /// before reading its answer.
    fn commit(&mut self, c: usize, kill: Option<Kill>) {
        let (txn, ops) = self.conns[c].open.take().expect("a transaction is open");
        let commit = Commit {
            txn,
            request: None,
            durability: None,
        };
        let stream = (self.conns[c].client.request(Kind::Commit, &commit.write()))
            .unwrap_or_else(|e| panic!("seed {}: a Commit is sent: {e}", self.seed));
        if let Some(kill) = kill {
            self.kill(kill);
        }
        let outcome = match self.conns[c].client.reply(stream) {
            Ok(_) => Outcome::Committed,
            Err(e @ Error::Server(_)) => {
                self.reached.expired += u64::from(refused(&e) == Some(true));
                Outcome::Aborted
            }
            Err(_) if kill.is_some() => Outcome::InDoubt,
            Err(e) => panic!("seed {}: a Commit is answered: {e}", self.seed),
        };
        self.record(outcome, ops);
    }

    /// Stop the server with SIGSTOP for `pause`, then continue it with SIGCONT.
    fn pause(&self, pause: Duration) {
        signal(self.pid(), libc::SIGSTOP);
        std::thread::sleep(pause);
        signal(self.pid(), libc::SIGCONT);
    }

    /// Kill the server with SIGKILL, at the point `at` names.
    fn kill(&mut self, at: Kill) {
        *self.reached.kills.entry(format!("{at:?}")).or_default() += 1;
        self.served.take().expect("a server runs").kill();
    }

    /// End the round: kill the server at a drawn point, then record each transaction left open
    /// as aborted, since no Commit of it was sent.
    fn end_round(&mut self) {
        let at = *self
            .rng
            .pick(&[Kill::InCommit, Kill::InCommit, Kill::InCall, Kill::Between]);
        let c = self.rng.below(CLIENTS as u64) as usize;
        if self.conns[c].open.is_none() {
            self.step(c);
        }
        match at {
            Kill::InCommit => self.commit(c, Some(at)),
            Kill::InCall => {
                let txn = self.conns[c].open.as_ref().expect("open").0;
                let options = CallOptions {
                    txn: Some(txn),
                    ..CallOptions::default()
                };
                (self.conns[c]
                    .client
                    .send_text(&read_text(0), Vec::new(), options))
                .unwrap_or_else(|e| panic!("seed {}: a call is sent: {e}", self.seed));
                self.kill(at);
            }
            Kill::Between => self.kill(at),
        }
        for conn in std::mem::take(&mut self.conns) {
            if let Some((_, ops)) = conn.open {
                self.record(Outcome::Aborted, ops);
            }
            if conn.client.close().is_err() {
                // The server is gone; the socket is released either way.
            }
        }
    }

    /// Read every key in one transaction and check that each element a transaction the
    /// clients saw commit appended is in its key's list.
    fn audit(&mut self) {
        let client = &mut self.conns[0].client;
        let txn = (client.begin(&Begin::default()))
            .unwrap_or_else(|e| panic!("seed {}: a Begin is answered: {e}", self.seed));
        let mut ops = Vec::new();
        for k in 0..KEYS {
            let options = CallOptions {
                txn: Some(txn),
                ..CallOptions::default()
            };
            let reply = (client.call_text(&read_text(k), Vec::new(), options))
                .unwrap_or_else(|e| panic!("seed {}: a read is answered: {e}", self.seed));
            ops.push(Op::Read {
                key: k,
                list: list(&reply),
            });
        }
        let commit = Commit {
            txn,
            request: None,
            durability: None,
        };
        (client.commit(&commit))
            .unwrap_or_else(|e| panic!("seed {}: a read-only commit is answered: {e}", self.seed));
        for t in self
            .history
            .iter()
            .filter(|t| t.outcome == Outcome::Committed)
        {
            for op in &t.ops {
                if let Op::Append { key, elem } = op {
                    let Op::Read { list, .. } = &ops[*key as usize] else {
                        unreachable!("the audit reads each key in order")
                    };
                    assert!(
                        list.contains(elem),
                        "seed {}: committed {:?} appended {elem} to {key}, lost after a restart: {list:?}",
                        self.seed,
                        t.id
                    );
                }
            }
        }
        self.record(Outcome::Committed, ops);
    }
}

/// Run one seed: create the database, then [`ROUNDS`] server lifetimes of drawn steps and
/// pauses, each ended by a SIGKILL and followed by a restart and an audit. Returns what it
/// reached and the history.
fn seeded(seed: u64) -> (Reached, Vec<Txn>) {
    let dir = Scratch::short("serve-elle");
    let db = dir.join("elle.adt");
    let limit = IDLE.as_millis();
    create(
        &db,
        SCHEMA,
        &format!("set setting IdleLimit = {{ limit: Some {{ value: {limit}ms }} }}\n"),
    );
    let mut run = Run {
        rng: Rng::new(seed),
        rt: OsRuntime::new(dir.path(), Backend::Pool { threads: 2 }),
        dir: &dir,
        db: &db,
        seed,
        served: None,
        conns: Vec::new(),
        history: Vec::new(),
        next_elem: 0,
        reached: Reached::default(),
    };
    for round in 0..ROUNDS {
        run.start();
        if round > 0 {
            run.audit();
        }
        let steps = 20 + run.rng.below(20);
        for _ in 0..steps {
            let c = run.rng.below(CLIENTS as u64) as usize;
            run.step(c);
            if run.rng.below(16) == 0 && run.conns.iter().any(|c| c.open.is_some()) {
                run.pause(IDLE * 2);
                run.reached.pauses_past_idle += 1;
            }
        }
        run.end_round();
    }
    run.start();
    run.audit();
    for conn in std::mem::take(&mut run.conns) {
        conn.client
            .goodbye()
            .unwrap_or_else(|e| panic!("seed {seed}: Goodbye: {e}"));
    }
    let (status, err) = run
        .served
        .take()
        .expect("a server runs")
        .stop(libc::SIGTERM);
    assert_eq!(
        (Some(0), String::new()),
        (status.code(), err),
        "seed {seed}"
    );
    (run.reached, run.history)
}

#[test]
fn a_list_append_workload_against_a_killed_and_paused_server_shows_no_anomaly_and_keeps_answered_commits()
 {
    let mut reached = Reached::default();
    let mut seeds = 0;
    for seed in profile::sweep(0..2) {
        let (r, history) = seeded(seed);
        let anomalies = check(&history).unwrap_or_else(|m| panic!("seed {seed}: {m:?}"));
        assert_eq!(
            Vec::<adtb_testkit::isolation::Anomaly>::new(),
            anomalies,
            "seed {seed}"
        );
        for (at, n) in r.kills {
            *reached.kills.entry(at).or_default() += n;
        }
        reached.pauses_past_idle += r.pauses_past_idle;
        reached.pauses_in_flight += r.pauses_in_flight;
        reached.expired += r.expired;
        reached.committed += r.committed;
        reached.in_doubt += r.in_doubt;
        seeds += 1;
    }
    let in_commit = reached.kills.get("InCommit").copied().unwrap_or(0);
    assert!(
        seeds >= 1
            && in_commit >= 1
            && reached.pauses_past_idle >= 1
            && reached.expired >= 1
            && reached.committed >= 1,
        "the run reaches a kill during a commit, a pause past the idle limit that expires a \
         transaction and a commit: {reached:?} over {seeds} seeds"
    );
}

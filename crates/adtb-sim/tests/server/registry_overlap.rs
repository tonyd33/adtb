//! Requests of one transaction sent by two connections with no wait between them, so that one
//! names it while a statement or the Commit of another runs, and a connection is lost while its
//! statement runs. The answers and the row left must be those of some order of the requests that
//! the model of the registry takes one at a time.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb::runtime::Threads;
use adtb::testing::Step;

use super::*;

const SEEDS: std::ops::Range<u64> = 1300..1304;

/// The transactions of a case.
const ROUNDS: u64 = 40;

/// How many times the engine offers the processor to another thread at each step that shows what
/// it does for a transaction.
const LINGER: usize = 24;

/// The connection that begins each transaction and names it last.
const LAST: usize = 3;

/// What the engine does for the transaction of the round, read from its steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Doing {
    #[default]
    Nothing,
    /// A statement of a call of this connection changed a row and has yet to end.
    Statement(usize),
    /// The Commit of this connection logged its record and has yet to answer.
    Commit(usize),
    /// The Rollback of this connection is to log its record and has yet to answer.
    Rollback(usize),
}

/// A request sent, and what became of it.
#[derive(Clone, Debug)]
struct Sent {
    conn: usize,
    kind: Kind,
    /// The round's clock as it was sent, and as its submit returned.
    from: u64,
    to: u64,
    /// Whether the submit refused it.
    refused: bool,
    /// Its answer, `None` once its connection was lost.
    answer: Option<Answer>,
    /// The round's clock once it was seen to hold the transaction no more.
    over: Option<u64>,
}

/// The requests of one transaction, and the states the search reached.
struct Round {
    rt: SimRuntime,
    clock: AtomicU64,
    doing: Mutex<Doing>,
    sent: Mutex<Vec<Sent>>,
    /// Whether requests are being sent.
    on: Mutex<bool>,
    met: Mutex<Met>,
}

/// How often a round met each overlap, as the engine's steps show them.
#[derive(Clone, Copy, Debug, Default)]
struct Met {
    /// Requests of one connection sent while a statement of the other's call ran.
    statement: usize,
    /// Requests of one connection sent while the other's Commit ran.
    commit: usize,
    /// Requests of one connection sent while the other's Rollback ran.
    rollback: usize,
    /// Connections lost while a statement of their call ran.
    lost: usize,
    /// Requests admitted to a transaction that another connection's request had ended.
    late: usize,
}

/// A request whose answer has not come: its index, its task and the value its batches held.
type Waiting = (usize, Task<SimRuntime>, Option<i64>);

impl Round {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    fn doing(&self) -> Doing {
        *self.doing.lock().expect("unpoisoned")
    }

    fn sent(&self) -> std::sync::MutexGuard<'_, Vec<Sent>> {
        self.sent.lock().expect("unpoisoned")
    }

    /// Returns the connection whose requests alone have no answer, and the kind of the request
    /// when they are one.
    fn holder(&self) -> Option<(usize, Option<Kind>)> {
        let sent = self.sent();
        let open: Vec<&Sent> = sent.iter().filter(|s| s.answer.is_none()).collect();
        let conn = open.first()?.conn;
        let lone = (open.len() == 1).then(|| open[0].kind);
        open.iter().all(|s| s.conn == conn).then_some((conn, lone))
    }

    /// Show what `step` says the engine does, for as long as other threads take [`LINGER`]
    /// turns.
    fn step(&self, step: Step) {
        if !*self.on.lock().expect("unpoisoned") {
            return;
        }
        let doing = match (step, self.holder()) {
            (Step::WriteChanged(_), Some((conn, _))) => Doing::Statement(conn),
            (Step::Logged, Some((conn, Some(Kind::Commit)))) => Doing::Commit(conn),
            (Step::Recording, Some((conn, Some(Kind::Rollback)))) => Doing::Rollback(conn),
            _ => return,
        };
        *self.doing.lock().expect("unpoisoned") = doing;
        for _ in 0..LINGER {
            self.rt.yield_now();
        }
        *self.doing.lock().expect("unpoisoned") = Doing::Nothing;
    }

    fn turns(&self, n: u64) {
        for _ in 0..n {
            self.rt.yield_now();
        }
    }

    /// Send a request of `kind` on `txn` from `conn`, numbered `c`. One sent and answered while
    /// a statement, the Commit or the Rollback of another connection runs is busy.
    fn send(
        &self,
        (conn, c): (&Conn, usize),
        (txn, row): (TxnId, i64),
        kind: Kind,
    ) -> Option<Waiting> {
        let before = self.doing();
        let i = self.sent().len();
        self.sent().push(Sent {
            conn: c,
            kind,
            from: self.tick(),
            to: u64::MAX,
            refused: false,
            answer: None,
            over: None,
        });
        let got = conn.request(txn, kind, row);
        let to = self.tick();
        let mut met = self.met.lock().expect("unpoisoned");
        let of = match before {
            Doing::Statement(of) if of != c => Some(&mut met.statement),
            Doing::Commit(of) if of != c => Some(&mut met.commit),
            Doing::Rollback(of) if of != c => Some(&mut met.rollback),
            _ => None,
        };
        if let Some(n) = of.filter(|_| before == self.doing()) {
            let got = got.as_ref().map(drop);
            assert_eq!(
                Err(&busy()),
                got,
                "{kind:?} of {c} during {before:?}: {:?}",
                self.sent()
            );
            *n += 1;
        }
        drop(met);
        let mut sent = self.sent();
        sent[i].to = to;
        match got {
            Ok(task) => Some((i, task, None)),
            Err(e) => {
                sent[i].refused = true;
                sent[i].answer = Some(Answer::Failed(e));
                sent[i].over = Some(to);
                None
            }
        }
    }

    /// Take the answers that have come of `waiting`.
    fn poll(&self, waiting: &mut Vec<Waiting>) {
        waiting.retain_mut(|(i, task, seen)| {
            let Some(a) = answered(task, seen) else {
                return true;
            };
            let over = Some(self.tick());
            let mut sent = self.sent();
            sent[*i].answer = Some(a);
            sent[*i].over = over;
            false
        });
    }

    fn finish(&self, waiting: &mut Vec<Waiting>, what: &str) {
        for _ in 0..500 {
            self.poll(waiting);
            if waiting.is_empty() {
                return;
            }
            sleep(&self.rt, &mut self.rt.io(), Duration::from_millis(1));
        }
        panic!("{what}: requests have no answer: {:?}", self.sent());
    }

    /// Lose connection `c`, whose requests wait, as a statement of its own runs when `during`.
    fn lose(&self, c: usize, waiting: &mut Vec<Waiting>, during: bool) {
        for _ in 0..200 {
            if !during || waiting.is_empty() || self.doing() == Doing::Statement(c) {
                break;
            }
            self.rt.yield_now();
            self.poll(waiting);
        }
        let runs = self.doing() == Doing::Statement(c) && !waiting.is_empty();
        while waiting.pop().is_some() {}
        if runs && self.doing() == Doing::Statement(c) {
            self.met.lock().expect("unpoisoned").lost += 1;
        }
    }

    /// Send the drawn requests of connection `c`, then take their answers or lose the
    /// connection, sending more from another when it was lost.
    fn client(&self, db: &Database<SimRuntime>, c: usize, on: (TxnId, i64), rng: &mut Rng) {
        let conn = Conn::new(db, Whose::Bound);
        let kinds = [
            Kind::Write,
            Kind::Write,
            Kind::Write,
            Kind::Write,
            Kind::Fail,
            Kind::Reg,
            Kind::Commit,
            Kind::Commit,
            Kind::Rollback,
        ];
        let mut waiting = Vec::new();
        for _ in 0..=rng.below(3) {
            self.turns(rng.below(16));
            let kind = *rng.pick(&kinds);
            if rng.below(2) == 0 || kind == Kind::Commit {
                self.finish(&mut waiting, "before a request");
            }
            self.poll(&mut waiting);
            waiting.extend(self.send((&conn, c), on, kind));
        }
        if c != 0 || rng.below(3) == 0 {
            return self.finish(&mut waiting, "at the end");
        }
        if rng.below(4) != 0 {
            waiting.extend(self.send((&conn, c), on, Kind::Write));
        }
        self.lose(c, &mut waiting, rng.below(4) != 0);
        let again = Conn::new(db, Whose::Bound);
        for _ in 0..rng.below(3) {
            self.turns(rng.below(16));
            waiting.extend(self.send((&again, 2), on, *rng.pick(&kinds)));
        }
        self.finish(&mut waiting, "of the new connection");
    }
}

/// An order of requests as far as the model has taken it.
#[derive(Clone)]
struct Taken {
    txn: Txn,
    committed: BTreeMap<i64, i64>,
    /// The requests received, and those that hold the transaction no more.
    received: Vec<bool>,
    over: Vec<bool>,
    /// The requests holding the transaction, in the order received.
    queue: VecDeque<usize>,
    late: usize,
}

impl Taken {
    /// Take the request at the head of the queue off it.
    fn pop(&mut self) {
        let i = self
            .queue
            .pop_front()
            .expect("a request holds the transaction");
        self.txn.queue.pop_front();
        if self.queue.is_empty() {
            self.txn.owner = None;
        }
        self.over[i] = true;
    }

    /// Returns whether request `i` of `sent` may be received next: each sent before it was
    /// received, and each seen to be over before it was sent is.
    fn may_receive(&self, sent: &[Sent], i: usize) -> bool {
        !self.received[i]
            && (0..sent.len()).all(|j| {
                let first = sent[j].to < sent[i].from;
                let over = sent[j].over.is_some_and(|at| at < sent[i].from);
                (self.received[j] || !first || i == j) && (self.over[j] || !over)
            })
    }

    /// Returns each way the head of the queue may run and let go of the transaction.
    fn runs(&self, sent: &[Sent]) -> Vec<Taken> {
        let Some(&i) = self.queue.front() else {
            return Vec::new();
        };
        let kind = sent[i].kind;
        let mut ran = self.clone();
        let answer = (ran.txn).applied(kind, &mut ran.committed, &mut Reached::default());
        let mut ways = Vec::new();
        if sent[i].answer.as_ref().is_none_or(|got| *got == answer) {
            ways.push(ran);
        }
        // A call whose connection was lost may never have run, or run and been taken back.
        if sent[i].answer.is_none() && !matches!(kind, Kind::Commit | Kind::Rollback) {
            let mut back = self.clone();
            let at = if kind == Kind::Reg { At::Reg } else { At::Text };
            back.txn.at = back.txn.at.or(Some(at));
            ways.extend([self.clone(), back]);
        }
        ways.iter_mut().for_each(Taken::pop);
        ways
    }

    /// Returns the state once request `i` is received, `None` when it was answered otherwise.
    fn receives(&self, sent: &[Sent], i: usize) -> Option<Taken> {
        let (s, mut next) = (&sent[i], self.clone());
        next.received[i] = true;
        let from = (s.conn, Whose::Bound);
        match (next.txn).refused(from, s.kind, &mut Reached::default()) {
            Some(e) => {
                let refusal = Answer::Failed(e);
                if s.answer.as_ref().is_some_and(|got| *got != refusal) {
                    return None;
                }
                next.over[i] = true;
                next.late += usize::from(!s.refused && s.answer.is_some());
            }
            None if s.refused => return None,
            None => {
                next.queue.push_back(i);
                next.txn.owner = Some(s.conn);
                next.txn.queue.push_back(Req {
                    conn: s.conn,
                    kind: s.kind,
                    task: None,
                    holding: None,
                });
            }
        }
        Some(next)
    }

    /// Returns how many requests were admitted late in an order of the rest of `sent` that gives
    /// each its answer and leaves `left` in the transaction's row, `None` without one.
    fn explains(&self, sent: &[Sent], left: i64) -> Option<usize> {
        if self.over.iter().all(|o| *o) {
            return (self.committed[&self.txn.row] == left).then_some(self.late);
        }
        let received = (0..sent.len())
            .filter(|&i| self.may_receive(sent, i))
            .filter_map(|i| self.receives(sent, i));
        let mut next = self.runs(sent).into_iter().chain(received);
        next.find_map(|n| n.explains(sent, left))
    }
}

fn overlapping(seed: u64) -> Met {
    let config = Config {
        switch_rate: 0.02,
        ..Config::default()
    };
    let mut sim = Sim::new(seed, config);
    run(&mut sim, |rt| {
        let opts = OpenOptions {
            registrations: vec![Registration::new("calls", CALLS)],
            ..options(3)
        };
        let db = open(&rt, FILE, &Log::new([APP]), &opts).expect("the database opens");
        let rows: Vec<String> = (1..=ROWS)
            .map(|k| format!("insert a {{ id: a.key({k}), v: 0 }}"))
            .collect();
        results(&db, &rows.join("\n"));
        results(&db, "set setting TransactionLimit = { limit: None }");
        let round = Arc::new(Round {
            rt: rt.clone(),
            clock: AtomicU64::new(0),
            doing: Mutex::default(),
            sent: Mutex::default(),
            on: Mutex::new(false),
            met: Mutex::default(),
        });
        let steps = Arc::downgrade(&round);
        db.testing().on_step(move |s| {
            if let Some(round) = steps.upgrade() {
                round.step(s);
            }
        });
        let mut rng = Rng::new(seed);
        let mut committed: BTreeMap<i64, i64> = (1..=ROWS).map(|k| (k, 0)).collect();
        for n in 0..ROUNDS {
            let row = 1 + (n as i64) % ROWS;
            let what = format!("seed {seed}, round {n}");
            let last = Conn::new(&db, Whose::Bound);
            let begin = last.begin().expect("a Begin is admitted");
            let txn = loop {
                if let Some(id) = answered_begin(&begin) {
                    break id;
                }
                sleep(&rt, &mut rt.io(), Duration::from_millis(1));
            };
            round.sent().clear();
            *round.on.lock().expect("unpoisoned") = true;
            let clients: Vec<_> = (0..2)
                .map(|c| {
                    let (round, db) = (round.clone(), db.clone());
                    let mut rng = Rng::new(rng.next_u64());
                    rt.spawn("client", move || round.client(&db, c, (txn, row), &mut rng))
                })
                .collect();
            clients.into_iter().for_each(|t| rt.join(t));
            sleep(&rt, &mut rt.io(), Duration::from_millis(20));
            *round.on.lock().expect("unpoisoned") = false;
            let gone = round.tick();
            for s in round.sent().iter_mut() {
                s.over = s.over.or(Some(gone));
            }
            let mut waiting: Vec<Waiting> = (round.send((&last, LAST), (txn, row), Kind::Rollback))
                .into_iter()
                .collect();
            round.finish(&mut waiting, &what);
            let text = format!("from x in a where x.id == a.key({row}) select x.v");
            let left = query(&db, &text)[0].parse().expect("the row's value");
            let sent = round.sent().clone();
            let start = Taken {
                txn: Txn::new(txn, Whose::Bound, row, committed[&row]),
                committed: committed.clone(),
                received: vec![false; sent.len()],
                over: vec![false; sent.len()],
                queue: VecDeque::new(),
                late: 0,
            };
            let late = start.explains(&sent, left).unwrap_or_else(|| {
                panic!(
                    "{what}: no order of these requests leaves {left} after {}: {sent:#?}",
                    committed[&row]
                )
            });
            round.met.lock().expect("unpoisoned").late += late;
            committed.insert(row, left);
        }
        let met = *round.met.lock().expect("unpoisoned");
        db.close().expect("the database closes");
        met
    })
}

/// Contract: a transaction runs one request at a time, from one connection at a time, whatever
/// overlaps. Two connections send drawn requests of one transaction, one of them lost at times;
/// some order of the requests, each taken at one instant between its send and its answer, gives
/// every answer the model's and leaves the row the model leaves.
#[test]
fn overlapping_requests_of_a_transaction_answer_as_some_order_of_them_does() {
    let mut all = Met::default();
    let seeds = sweep(SEEDS);
    let cases = (seeds.end - seeds.start) as usize;
    for seed in seeds {
        let m = overlapping(seed);
        eprintln!("seed {seed}: {m:?}");
        all.statement += m.statement;
        all.commit += m.commit;
        all.rollback += m.rollback;
        all.lost += m.lost;
        all.late += m.late;
    }
    for (what, got, per_case) in [
        ("requests during another's statement", all.statement, 3),
        ("requests during another's Commit", all.commit, 3),
        ("requests during another's Rollback", all.rollback, 1),
        ("connections lost during their statement", all.lost, 3),
        ("requests admitted late", all.late, 1),
    ] {
        assert_reached(what, got, per_case * cases);
    }
}

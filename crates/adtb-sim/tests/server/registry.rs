//! The registry of interactive transactions under generated requests: Begin, calls, Commit and
//! Rollback from two connections of one role bound to one registration, an unbound connection of
//! that role and a connection of another role, with disconnects and idle expiry. Each answer, its
//! order and the committed rows are judged against a model of the registry: a request from
//! another connection while one holds the transaction is busy, requests of one connection run in
//! the order received, a transaction of another role or binding is unknown before an expired one
//! is disclosed, a failed call takes back only its own effects, a serialization failure ends
//! the transaction and a Rollback of a transaction the engine ended succeeds.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Clock, Instant, Runtime};
use adtb::{
    Capability, Completion, ConflictOn, Database, Error, Log, Observation, OpenOptions, Pins,
    Registration, RejectReason, RequestId, RetryReason, RoleBinding, RoleSession, Task,
    TaskOptions, TxnId, TxnOptions, Value,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::{query, results};
use adtb_simkit::open::{FILE, open, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};

const APP: &str = r"module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
";

const GRANTS: &str = "module app
grant read a to other
grant update a to other
grant insert a to other
";

const CALLS: &str = "import app
query v (k: I64) -> Set I64 = from x in a where x.id == a.key(k) select x.v
";

/// The seeds of the search.
const SEEDS: std::ops::Range<u64> = 1200..1204;

/// The steps of a case.
const STEPS: u64 = 300;

/// The rows the transactions write, each held by at most one open transaction.
const ROWS: i64 = 8;

/// The idle limit the file sets.
const IDLE: Duration = Duration::from_secs(60);

/// The longest the steps between two expiries may take, well inside the idle limit.
const AWAKE: Duration = Duration::from_secs(40);

/// Who a connection authenticates as and what it binds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whose {
    /// The owner, bound to the registration.
    Bound,
    /// The owner, unbound.
    Unbound,
    /// The role `other`, unbound.
    Other,
}

/// The connections: two bound alike, one unbound of the same role, one of another role.
const CONNS: [Whose; 4] = [Whose::Bound, Whose::Bound, Whose::Unbound, Whose::Other];

impl Whose {
    fn role(self) -> &'static str {
        match self {
            Whose::Bound | Whose::Unbound => "owner",
            Whose::Other => "other",
        }
    }
}

struct Conn {
    session: RoleSession<SimRuntime>,
    binding: Option<RoleBinding<SimRuntime>>,
}

impl Conn {
    fn new(db: &Database<SimRuntime>, whose: Whose) -> Conn {
        let session = (db.role_authority().session(whose.role())).expect("a session");
        let binding = (whose == Whose::Bound).then(|| {
            (db.role_authority()
                .bind(&session, "calls", &Pins::default()))
            .expect("it binds")
        });
        Conn { session, binding }
    }

    fn begin(&self) -> Result<Task<SimRuntime>, Error> {
        let opts = TxnOptions::default();
        match &self.binding {
            Some(b) => b.begin(&opts),
            None => self.session.begin(&opts),
        }
    }

    fn request(&self, txn: TxnId, kind: Kind, row: i64) -> Result<Task<SimRuntime>, Error> {
        let n = format!("a.key({row})");
        let text = match kind {
            Kind::Write => format!("update x in a where x.id == {n} set {{ x with v: x.v + 1 }}"),
            Kind::Fail => format!(
                "update x in a where x.id == {n} set {{ x with v: x.v + 1 }}\n\
                 insert a {{ id: {n}, v: 0 }}"
            ),
            Kind::Hold => format!("from x in a where x.id == {n} select x.v"),
            Kind::Reg => {
                let b = self.binding.as_ref().expect("a registered call is bound");
                let task = b.submit_in(txn, 1, vec![Value::Int(row)], TaskOptions::default())?;
                task.supply(usize::MAX);
                return Ok(task);
            }
            Kind::Commit => {
                return match &self.binding {
                    Some(b) => b.commit(txn, None, None),
                    None => self.session.commit(txn, None, None),
                };
            }
            Kind::Rollback => {
                return match &self.binding {
                    Some(b) => b.rollback(txn),
                    None => self.session.rollback(txn),
                };
            }
        };
        let task = match &self.binding {
            Some(b) => b.submit_text_in(txn, &text, &[], TaskOptions::default()),
            None => (self.session).submit_text_in(txn, &text, &[], TaskOptions::default()),
        }?;
        if kind != Kind::Hold {
            task.supply(usize::MAX);
        }
        Ok(task)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Add one to the transaction's row.
    Write,
    /// Add one to the row, then fail inserting its key again.
    Fail,
    /// Read the row with no capacity, holding the transaction until released.
    Hold,
    /// Read the row through the registration.
    Reg,
    Commit,
    Rollback,
}

/// The version a transaction's calls run at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Text,
    Reg,
}

/// What a request is answered.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    /// A call's provisional result, the value of the row it read.
    Provisional(Option<i64>),
    Committed,
    RolledBack,
    Failed(Error),
}

/// A request of a transaction, received and not yet answered.
#[derive(Clone)]
struct Req {
    conn: usize,
    kind: Kind,
    /// The task, `None` once its connection was lost.
    task: Option<Arc<Task<SimRuntime>>>,
    /// Set once the request is a read holding the transaction until released.
    holding: Option<i64>,
}

/// How the transaction itself stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Open,
    Expired,
    /// Aborted by a serialization failure.
    Aborted,
    /// Committed or rolled back.
    Ended,
}

/// A transaction as the model holds it.
#[derive(Clone)]
struct Txn {
    id: TxnId,
    whose: Whose,
    row: i64,
    /// The row's value its calls read, its own write when it wrote one.
    seen: i64,
    wrote: bool,
    slot: Slot,
    /// Whether the registry still answers for it.
    listed: bool,
    /// Its first read ran: its snapshot is taken.
    read: bool,
    /// A call of it wrote or tried to write its row.
    touched: bool,
    /// A commit of another changed its row after its snapshot.
    stale: bool,
    at: Option<At>,
    owner: Option<usize>,
    queue: VecDeque<Req>,
}

impl Txn {
    fn new(id: TxnId, whose: Whose, row: i64, seen: i64) -> Txn {
        Txn {
            id,
            whose,
            row,
            seen,
            wrote: false,
            slot: Slot::Open,
            listed: true,
            read: false,
            touched: false,
            stale: false,
            at: None,
            owner: None,
            queue: VecDeque::new(),
        }
    }

    fn same_key(&self, whose: Whose) -> bool {
        self.whose == whose
    }

    /// Returns how the registry answers a request of `kind` from connection `conn` of `whose`, or
    /// `None` when it queues the request.
    fn refused(
        &mut self,
        (conn, whose): (usize, Whose),
        kind: Kind,
        r: &mut Reached,
    ) -> Option<Error> {
        if !self.listed {
            r.unknown_ended += 1;
            return Some(unknown());
        }
        if !self.same_key(whose) {
            if self.whose.role() != whose.role() {
                r.unknown_role += 1;
            } else {
                r.unknown_binding += 1;
            }
            if self.slot == Slot::Expired {
                r.expired_hidden += 1;
            }
            return Some(unknown());
        }
        match (self.slot, kind) {
            (Slot::Expired | Slot::Aborted, Kind::Rollback) | (Slot::Open | Slot::Ended, _) => {}
            (Slot::Expired, _) => {
                self.listed &= kind != Kind::Commit;
                r.expired_submit += 1;
                return Some(expired());
            }
            (Slot::Aborted, _) => {
                self.listed &= kind != Kind::Commit;
                r.unknown_ended += 1;
                return Some(unknown());
            }
        }
        if !self.queue.is_empty() && self.owner != Some(conn) {
            r.busy += 1;
            return Some(busy());
        }
        if !self.queue.is_empty() {
            r.queued += 1;
        }
        None
    }

    /// Returns the answer of the request of `kind` at the head of the queue, applying it, its
    /// commit to `committed`.
    fn applied(
        &mut self,
        kind: Kind,
        committed: &mut BTreeMap<i64, i64>,
        r: &mut Reached,
    ) -> Answer {
        match (self.slot, kind) {
            (Slot::Ended, _) => return Answer::Failed(unknown()),
            (slot @ (Slot::Expired | Slot::Aborted), Kind::Rollback) => {
                self.slot = Slot::Ended;
                self.listed = false;
                r.ended_rolled_back[usize::from(slot == Slot::Aborted)] += 1;
                return Answer::RolledBack;
            }
            (Slot::Expired, _) => {
                self.listed &= kind != Kind::Commit;
                r.expired_queued += 1;
                return Answer::Failed(expired());
            }
            (Slot::Aborted, _) => {
                self.listed &= kind != Kind::Commit;
                return Answer::Failed(unknown());
            }
            (Slot::Open, _) => {}
        }
        let at = match kind {
            Kind::Commit => {
                self.slot = Slot::Ended;
                self.listed = false;
                if self.wrote {
                    committed.insert(self.row, self.seen);
                }
                r.committed += 1;
                return Answer::Committed;
            }
            Kind::Rollback => {
                self.slot = Slot::Ended;
                self.listed = false;
                r.rolled_back += 1;
                return Answer::RolledBack;
            }
            Kind::Reg => At::Reg,
            Kind::Write | Kind::Fail | Kind::Hold => At::Text,
        };
        if self.at.is_some_and(|fixed| fixed != at) {
            r.mixed += 1;
            return Answer::Failed(Error::Rejected {
                reason: RejectReason::MixedVersions,
            });
        }
        self.at = Some(at);
        if matches!(kind, Kind::Hold | Kind::Reg) {
            self.read = true;
            return Answer::Provisional(Some(self.seen));
        }
        self.touched = true;
        if self.stale {
            self.slot = Slot::Aborted;
            r.serialization += 1;
            return Answer::Failed(Error::Retry {
                reason: RetryReason::Serialization {
                    txn: self.id,
                    on: ConflictOn::Relation("app::a.Item".to_owned()),
                },
            });
        }
        if kind == Kind::Fail {
            r.taken_back += 1;
            return Answer::Failed(duplicate(self.row));
        }
        self.seen += 1;
        self.wrote = true;
        Answer::Provisional(None)
    }
}

/// What the cases reached, for the floors.
#[derive(Default)]
struct Reached {
    busy: usize,
    queued: usize,
    unknown_never: usize,
    unknown_ended: usize,
    /// Rollbacks of a transaction the engine ended, past a limit and by a serialization failure.
    ended_rolled_back: [usize; 2],
    unknown_role: usize,
    unknown_binding: usize,
    expired_hidden: usize,
    expired_submit: usize,
    expired_queued: usize,
    expired_holding: usize,
    taken_back: usize,
    serialization: usize,
    committed: usize,
    rolled_back: usize,
    mixed: usize,
    dropped_holds: usize,
    orphaned_ends: usize,
    released: usize,
}

struct Case<'d> {
    rt: SimRuntime,
    db: &'d Database<SimRuntime>,
    conns: Vec<Conn>,
    txns: Vec<Txn>,
    committed: BTreeMap<i64, i64>,
    reached: Reached,
    awake: Instant,
    seed: u64,
    step: u64,
}

fn unknown() -> Error {
    Error::Rejected {
        reason: RejectReason::UnknownTransaction,
    }
}

fn busy() -> Error {
    Error::Rejected {
        reason: RejectReason::TransactionBusy,
    }
}

fn expired() -> Error {
    Error::Rejected {
        reason: RejectReason::TransactionExpired {
            limit: IDLE,
            idle: true,
        },
    }
}

/// Returns the task's answer once it has one, `None` while it has none, keeping in `seen` the
/// value its batches held.
fn answered(task: &Task<SimRuntime>, seen: &mut Option<i64>) -> Option<Answer> {
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => return None,
            Observation::Layout(_) => {}
            Observation::Batch(b) => {
                let rows = b.rows().expect("a task of values");
                *seen = rows.first().map(|v| match v {
                    Value::Int(n) => *n,
                    other => panic!("the row's value: {other:?}"),
                });
            }
            Observation::End => task.drained(),
            Observation::Done(Completion::Provisional { .. }) => {
                return Some(Answer::Provisional(*seen));
            }
            Observation::Done(Completion::Committed { .. }) => return Some(Answer::Committed),
            Observation::Done(Completion::RolledBack) => return Some(Answer::RolledBack),
            Observation::Done(Completion::Failed(e)) => return Some(Answer::Failed(e)),
            Observation::Done(other) => panic!("a request of a transaction completes as {other:?}"),
        }
    }
}

impl Case<'_> {
    fn what(&self) -> String {
        format!("seed {}, step {}", self.seed, self.step)
    }

    fn pause(&self, ms: u64) {
        sleep(&self.rt, &mut self.rt.io(), Duration::from_millis(ms));
    }

    /// Returns the task's answer, waiting a millisecond at a time up to 200.
    fn answer(&self, task: &Task<SimRuntime>, what: &str) -> Answer {
        let mut seen = None;
        for _ in 0..200 {
            if let Some(a) = answered(task, &mut seen) {
                return a;
            }
            self.pause(1);
        }
        panic!("{}: {what} has no answer", self.what());
    }

    /// Wait until the read `task` has formed its output and waits for capacity.
    fn holds(&self, task: &Task<SimRuntime>, what: &str) {
        for _ in 0..200 {
            match task.observe(Waker::noop()) {
                Observation::Layout(_) => return,
                Observation::Pending => self.pause(1),
                other => panic!("{}: {what} holds, not {other:?}", self.what()),
            }
        }
        panic!("{}: {what} never ran", self.what());
    }

    fn free_rows(&self) -> Vec<i64> {
        (1..=ROWS)
            .filter(|r| {
                !self
                    .txns
                    .iter()
                    .any(|t| t.slot == Slot::Open && t.row == *r)
            })
            .collect()
    }

    fn begin(&mut self, rng: &mut Rng) {
        let rows = self.free_rows();
        let Some(&row) = rng.pick_some(&rows) else {
            return;
        };
        let conn = rng.below(CONNS.len() as u64) as usize;
        let what = format!("{}: a Begin of connection {conn}", self.what());
        let task = self.conns[conn]
            .begin()
            .unwrap_or_else(|e| panic!("{what}: {e:?}"));
        let id = loop {
            match answered_begin(&task) {
                Some(id) => break id,
                None => self.pause(1),
            }
        };
        assert!(
            self.txns.iter().all(|t| t.id != id) && id.get() > 0,
            "{what}: a fresh positive id"
        );
        let seen = self.committed[&row];
        self.txns.push(Txn::new(id, CONNS[conn], row, seen));
    }

    /// Returns how the registry answers a request of `kind` from `conn` naming the transaction at
    /// `t`, or `None` when it queues the request.
    fn refused(&mut self, conn: usize, t: Option<usize>, kind: Kind) -> Option<Error> {
        let Some(t) = t else {
            self.reached.unknown_never += 1;
            return Some(unknown());
        };
        self.txns[t].refused((conn, CONNS[conn]), kind, &mut self.reached)
    }

    fn request(&mut self, rng: &mut Rng) {
        let conn = *rng.pick(&[0, 0, 0, 1, 1, 1, 2, 3]);
        let whose = CONNS[conn];
        let kinds: &[Kind] = match whose {
            Whose::Bound => &[
                Kind::Write,
                Kind::Fail,
                Kind::Fail,
                Kind::Hold,
                Kind::Hold,
                Kind::Hold,
                Kind::Reg,
                Kind::Commit,
                Kind::Commit,
                Kind::Rollback,
            ],
            Whose::Unbound | Whose::Other => &[
                Kind::Write,
                Kind::Fail,
                Kind::Fail,
                Kind::Hold,
                Kind::Hold,
                Kind::Hold,
                Kind::Commit,
                Kind::Rollback,
            ],
        };
        let t = match rng.below(12) {
            0 => None,
            _ if self.txns.is_empty() => None,
            _ => Some(self.pick_txn(rng, conn)),
        };
        let stale = t.is_some_and(|t| self.txns[t].stale);
        let kind = match rng.below(2) {
            0 if stale => *rng.pick(&[Kind::Write, Kind::Fail]),
            _ => *rng.pick(kinds),
        };
        let id = match t {
            Some(t) => self.txns[t].id,
            None => TxnId::from_raw(1 + rng.below(1 << 40) as i64),
        };
        self.send(conn, (t, id), kind);
    }

    /// Roll back a transaction a serialization failure aborted, from a connection of its key.
    fn end_aborted(&mut self, rng: &mut Rng) {
        let aborted: Vec<usize> = (0..self.txns.len())
            .filter(|t| self.txns[*t].slot == Slot::Aborted && self.txns[*t].listed)
            .collect();
        let Some(&t) = rng.pick_some(&aborted) else {
            return;
        };
        let conns: Vec<usize> = (0..CONNS.len())
            .filter(|c| self.txns[t].same_key(CONNS[*c]))
            .collect();
        let conn = *rng.pick(&conns);
        self.send(conn, (Some(t), self.txns[t].id), Kind::Rollback);
    }

    /// Queue a Commit or Rollback behind a read holding a transaction, from the read's
    /// connection.
    fn end_behind(&mut self, rng: &mut Rng) {
        let held: Vec<usize> = (0..self.txns.len())
            .filter(|t| (self.txns[*t].queue.front()).is_some_and(|r| r.holding.is_some()))
            .collect();
        let Some(&t) = rng.pick_some(&held) else {
            return;
        };
        let conn = self.txns[t].queue[0].conn;
        let kind = *rng.pick(&[Kind::Commit, Kind::Rollback]);
        self.send(conn, (Some(t), self.txns[t].id), kind);
    }

    /// Send a request of `kind` from `conn` naming `id`, the model's transaction `t` if any, and
    /// check its answer at the submit, and each answer it lets run.
    fn send(&mut self, conn: usize, (t, id): (Option<usize>, TxnId), kind: Kind) {
        let row = t.map_or(1, |t| self.txns[t].row);
        let what = format!("{}: {kind:?} of connection {conn} on {id:?}", self.what());
        let got = self.conns[conn].request(id, kind, row);
        match self.refused(conn, t, kind) {
            Some(want) => {
                assert_eq!(Some(want), got.err(), "{what}");
            }
            None => {
                let task = got.unwrap_or_else(|e| panic!("{what}: admitted: {e:?}"));
                let t = t.expect("a queued request names a transaction");
                let txn = &mut self.txns[t];
                txn.owner = Some(conn);
                txn.queue.push_back(Req {
                    conn,
                    kind,
                    task: Some(Arc::new(task)),
                    holding: None,
                });
                self.settle(t);
            }
        }
    }

    /// Returns a transaction to name: mostly an open one of the connection's key, often one with
    /// requests waiting.
    fn pick_txn(&self, rng: &mut Rng, conn: usize) -> usize {
        let mine: Vec<usize> = (0..self.txns.len())
            .filter(|t| {
                let x = &self.txns[*t];
                x.slot == Slot::Open && x.same_key(CONNS[conn])
            })
            .collect();
        let held: Vec<usize> = (mine.iter().copied())
            .filter(|t| !self.txns[*t].queue.is_empty())
            .collect();
        let any = rng.below(self.txns.len() as u64) as usize;
        match rng.below(6) {
            0 => any,
            1..=3 if !held.is_empty() => *rng.pick(&held),
            _ => rng.pick_some(&mine).copied().unwrap_or(any),
        }
    }

    /// Answer the requests of transaction `t` in order until one holds it or none is left.
    fn settle(&mut self, t: usize) {
        loop {
            let Some(head) = self.txns[t].queue.front() else {
                self.txns[t].owner = None;
                return;
            };
            if head.holding.is_some() {
                return;
            }
            let kind = head.kind;
            let want = self.txns[t].applied(kind, &mut self.committed, &mut self.reached);
            let what = format!("{}: {kind:?} of {:?}", self.what(), self.txns[t].id);
            let mut head = self.txns[t].queue.pop_front().expect("the head");
            if let (Some(task), Kind::Hold, Answer::Provisional(Some(v))) =
                (&head.task, kind, &want)
            {
                self.holds(task, &what);
                head.holding = Some(*v);
                self.txns[t].queue.push_front(head);
                return;
            }
            match &head.task {
                Some(task) => assert_eq!(want, self.answer(task, &what), "{what}"),
                None => self.reached.orphaned_ends += 1,
            }
        }
    }

    /// Give capacity to a read holding a transaction, take its row and let the transaction's
    /// later requests run.
    fn release(&mut self, rng: &mut Rng) {
        let held: Vec<usize> = (0..self.txns.len())
            .filter(|t| (self.txns[*t].queue.front()).is_some_and(|r| r.holding.is_some()))
            .collect();
        let Some(&t) = rng.pick_some(&held) else {
            return;
        };
        let head = self.txns[t].queue.pop_front().expect("the head");
        let task = head.task.expect("a holding read's connection is live");
        let want = Answer::Provisional(head.holding);
        if self.txns[t].slot == Slot::Expired {
            self.reached.expired_holding += 1;
        }
        task.supply(usize::MAX);
        let what = format!("{}: the release of {:?}", self.what(), self.txns[t].id);
        assert_eq!(want, self.answer(&task, &what), "{what}");
        self.reached.released += 1;
        self.settle(t);
    }

    /// Lose connection `conn`: its calls are dropped, its Commits and Rollbacks run on. The
    /// model's next request comes once the calls dropped have let go of their transactions.
    fn disconnect(&mut self, rng: &mut Rng) {
        let queued: Vec<usize> = (self.txns.iter())
            .flat_map(|t| t.queue.iter().skip(1).map(|r| r.conn))
            .collect();
        let conn = match rng.pick_some(&queued) {
            Some(c) if rng.below(2) == 0 => *c,
            _ => rng.below(CONNS.len() as u64) as usize,
        };
        let mut lost = false;
        for t in 0..self.txns.len() {
            let queue = std::mem::take(&mut self.txns[t].queue);
            let mut kept = VecDeque::new();
            // The last request is dropped first: a call dropped later could start as the one
            // before it lets go of the transaction.
            for mut req in queue.into_iter().rev() {
                if req.conn != conn {
                    kept.push_front(req);
                    continue;
                }
                match req.kind {
                    Kind::Commit | Kind::Rollback => {
                        req.task = None;
                        kept.push_front(req);
                    }
                    _ if req.holding.is_some() => self.reached.dropped_holds += 1,
                    _ => {}
                }
                lost = true;
            }
            self.txns[t].queue = kept;
        }
        self.conns[conn] = Conn::new(self.db, CONNS[conn]);
        if lost {
            self.pause(20);
        }
        for t in 0..self.txns.len() {
            self.settle(t);
        }
    }

    /// Commit a write of another to the row of an open transaction that read it and has not
    /// written it, so that its next write fails with a serialization failure.
    fn conflict(&mut self, rng: &mut Rng) {
        let open: Vec<usize> = (0..self.txns.len())
            .filter(|t| {
                let x = &self.txns[*t];
                x.slot == Slot::Open && x.read && !x.touched && !x.stale
            })
            .collect();
        let Some(&t) = rng.pick_some(&open) else {
            return;
        };
        let row = self.txns[t].row;
        results(
            self.db,
            &format!("update x in a where x.id == a.key({row}) set {{ x with v: x.v + 1 }}"),
        );
        *self.committed.get_mut(&row).expect("the row") += 1;
        self.txns[t].stale = true;
    }

    /// Let every open transaction pass its idle limit.
    fn expire(&mut self) {
        sleep(&self.rt, &mut self.rt.io(), IDLE + Duration::from_secs(1));
        for t in &mut self.txns {
            if t.slot == Slot::Open {
                t.slot = Slot::Expired;
            }
        }
        self.awake = self.rt.now();
    }

    fn check(&self) {
        let got = query(self.db, "from x in a select { id: x.id, v: x.v }");
        let want: Vec<String> = (self.committed.iter())
            .map(|(k, v)| format!("{{ id: a.key({k}), v: {v} }}"))
            .collect();
        let mut got = got;
        got.sort();
        let mut want = want;
        want.sort();
        assert_eq!(want, got, "{}: the committed rows", self.what());
    }

    fn work(&mut self, rng: &mut Rng) {
        if self.rt.now().saturating_since(self.awake) > AWAKE {
            self.expire();
        }
        let behind = (self.txns.iter()).any(|t| t.queue.len() > 1 && t.queue[0].holding.is_some());
        match rng.below(30) {
            0..=2 => self.begin(rng),
            3..=13 => self.request(rng),
            14..=16 => self.release(rng),
            17 | 18 => self.disconnect(rng),
            19 | 20 | 26 => self.conflict(rng),
            21 | 27 if behind || rng.below(4) == 0 => self.expire(),
            22 | 23 => self.end_behind(rng),
            24 | 28 | 29 => self.end_aborted(rng),
            _ => self.check(),
        }
    }
}

/// Returns the transaction a Begin answered, `None` before it answers.
pub(super) fn answered_begin(task: &Task<SimRuntime>) -> Option<TxnId> {
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => return None,
            Observation::End => task.drained(),
            Observation::Done(Completion::Begun { txn }) => return Some(txn),
            other => panic!("a Begin answers {other:?}"),
        }
    }
}

/// Returns the refusal of an insert of the key of row `row`, which exists.
fn duplicate(row: i64) -> Error {
    Error::Rejected {
        reason: RejectReason::KeyViolation {
            relation: "app::a".to_owned(),
            key: format!("a.key({row})"),
        },
    }
}

fn case(seed: u64) -> Reached {
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        let opts = OpenOptions {
            registrations: vec![Registration::new("calls", CALLS)],
            ..options(2)
        };
        let db = open(&rt, FILE, &Log::new([APP]), &opts).expect("the database opens");
        let authority = db.role_authority();
        authority.create_role("other").expect("the role");
        (authority.grant_capability("other", Capability::Adhoc, false)).expect("adhoc");
        db.close().expect("close");
        let db = open(&rt, FILE, &Log::new([APP, GRANTS]), &opts).expect("the database opens");
        let rows: Vec<String> = (1..=ROWS)
            .map(|k| format!("insert a {{ id: a.key({k}), v: 0 }}"))
            .collect();
        results(&db, &rows.join("\n"));
        results(
            &db,
            "set setting TransactionLimit = { limit: None }\n\
             set setting IdleLimit = { limit: Some { value: 60s } }",
        );
        let mut c = Case {
            rt: rt.clone(),
            db: &db,
            conns: CONNS.iter().map(|w| Conn::new(&db, *w)).collect(),
            txns: Vec::new(),
            committed: (1..=ROWS).map(|k| (k, 0)).collect(),
            reached: Reached::default(),
            awake: rt.now(),
            seed,
            step: 0,
        };
        let mut rng = Rng::new(seed);
        for step in 0..STEPS {
            c.step = step;
            c.work(&mut rng);
        }
        c.expire();
        for t in 0..c.txns.len() {
            if let Some(head) = c.txns[t].queue.pop_front() {
                drop(head);
            }
            c.settle(t);
        }
        c.check();
        let reached = std::mem::take(&mut c.reached);
        drop(c);
        db.close().expect("the database closes");
        reached
    })
}

/// Generated requests from two bound connections of the owner, an unbound one of the owner and
/// one of another role, with releases of holding reads, disconnects, conflicting commits and idle
/// expiry. Each answer is the model's: busy, queued in order, unknown for another role or
/// binding before expiry is disclosed, expired, a failed call taken back alone, a serialization
/// failure ending the transaction, and the committed rows.
#[test]
fn the_registry_answers_generated_requests_as_its_model_does() {
    let mut all = Reached::default();
    let seeds = sweep(SEEDS);
    let cases = (seeds.end - seeds.start) as usize;
    for seed in seeds {
        let r = case(seed);
        all.busy += r.busy;
        all.queued += r.queued;
        all.unknown_never += r.unknown_never;
        all.unknown_ended += r.unknown_ended;
        all.ended_rolled_back[0] += r.ended_rolled_back[0];
        all.ended_rolled_back[1] += r.ended_rolled_back[1];
        all.unknown_role += r.unknown_role;
        all.unknown_binding += r.unknown_binding;
        all.expired_hidden += r.expired_hidden;
        all.expired_submit += r.expired_submit;
        all.expired_queued += r.expired_queued;
        all.expired_holding += r.expired_holding;
        all.taken_back += r.taken_back;
        all.serialization += r.serialization;
        all.committed += r.committed;
        all.rolled_back += r.rolled_back;
        all.mixed += r.mixed;
        all.dropped_holds += r.dropped_holds;
        all.orphaned_ends += r.orphaned_ends;
        all.released += r.released;
    }
    let floor = |per_case: usize| per_case * cases;
    for (what, got, per_case) in [
        ("busy requests", all.busy, 2),
        ("requests queued behind another", all.queued, 4),
        ("unknown ids", all.unknown_never, 8),
        ("ended transactions", all.unknown_ended, 10),
        (
            "rollbacks of expired transactions",
            all.ended_rolled_back[0],
            1,
        ),
        (
            "rollbacks of aborted transactions",
            all.ended_rolled_back[1],
            1,
        ),
        ("transactions of another role", all.unknown_role, 5),
        ("transactions of another binding", all.unknown_binding, 6),
        ("expired transactions hidden", all.expired_hidden, 6),
        ("expired at the submit", all.expired_submit, 3),
        ("expired in the queue", all.expired_queued, 1),
        (
            "holding reads of expired transactions",
            all.expired_holding,
            1,
        ),
        ("failed calls taken back", all.taken_back, 3),
        ("serialization failures", all.serialization, 1),
        ("commits", all.committed, 3),
        ("rollbacks", all.rolled_back, 2),
        ("mixed versions", all.mixed, 1),
        ("holding reads dropped", all.dropped_holds, 1),
        ("ends whose connection was lost", all.orphaned_ends, 1),
        ("holding reads released", all.released, 3),
    ] {
        assert_reached(what, got, floor(per_case));
    }
}

/// Returns the task's answer, waiting a millisecond at a time up to 500.
fn finished(rt: &SimRuntime, task: &Task<SimRuntime>, what: &str) -> Answer {
    let mut seen = None;
    for _ in 0..500 {
        if let Some(a) = answered(task, &mut seen) {
            return a;
        }
        sleep(rt, &mut rt.io(), Duration::from_millis(1));
    }
    panic!("{what} has no answer");
}

/// Run `body` on a database with one worker, rows 1 and 2 of `a` at 0, an idle limit of 60 s,
/// and two unbound connections: one with transactions, one whose calls wait on them. Returns
/// the rows of `a` after `body`.
fn one_worker(seed: u64, body: impl FnOnce(&SimRuntime, &Conn, &Conn)) -> Vec<String> {
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        let db = open(&rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
        results(
            &db,
            "insert a { id: a.key(1), v: 0 }\ninsert a { id: a.key(2), v: 0 }",
        );
        results(
            &db,
            "set setting TransactionLimit = { limit: None }\n\
             set setting IdleLimit = { limit: Some { value: 60s } }",
        );
        let a = Conn::new(&db, Whose::Unbound);
        let b = Conn::new(&db, Whose::Unbound);
        body(&rt, &a, &b);
        drop((a, b));
        let rows = query(&db, "from x in a select { id: x.id, v: x.v }");
        db.close().expect("the database closes");
        rows
    })
}

/// Begin a transaction on `a`, write row `row` in it and submit from `b` a call that waits on
/// that write. Returns the transaction and the waiting call.
fn written(rt: &SimRuntime, (a, b): (&Conn, &Conn), row: i64) -> (TxnId, Task<SimRuntime>) {
    let begin = a.begin().expect("a Begin is admitted");
    let t = loop {
        if let Some(id) = answered_begin(&begin) {
            break id;
        }
        sleep(rt, &mut rt.io(), Duration::from_millis(1));
    };
    let write = a
        .request(t, Kind::Write, row)
        .expect("the write is admitted");
    assert_eq!(Answer::Provisional(None), finished(rt, &write, "the write"));
    let text = format!("update x in a where x.id == a.key({row}) set {{ x with v: x.v + 1 }}");
    let waiter = b.session.submit_text(&text, &[], TaskOptions::default());
    let waiter = waiter.expect("the call is admitted");
    waiter.supply(usize::MAX);
    sleep(rt, &mut rt.io(), Duration::from_millis(5));
    assert_eq!(
        None,
        answered(&waiter, &mut None),
        "the call waits on the write"
    );
    (t, waiter)
}

/// On one worker, while a call of another session waits on an interactive transaction's write,
/// a read of the transaction runs and holds it with no capacity, a Commit queues behind the read,
/// and cancelling the read lets the Commit run and the waiting call rerun after it.
#[test]
fn a_commit_queued_behind_a_read_at_zero_capacity_runs_once_the_read_is_cancelled() {
    let rows = one_worker(31, |rt, a, b| {
        let (t, waiter) = written(rt, (a, b), 1);
        let hold = a.request(t, Kind::Hold, 1).expect("the read is admitted");
        let ran = (0..200).any(|_| {
            let formed = matches!(hold.observe(Waker::noop()), Observation::Layout(_));
            sleep(rt, &mut rt.io(), Duration::from_millis(1));
            formed
        });
        assert!(ran, "the read runs on the one worker while the call waits");
        let commit = a
            .request(t, Kind::Commit, 1)
            .expect("the commit is admitted");
        sleep(rt, &mut rt.io(), Duration::from_millis(5));
        assert_eq!(
            None,
            answered(&commit, &mut None),
            "the commit waits behind the read"
        );
        hold.cancel();
        assert_eq!(Answer::Committed, finished(rt, &commit, "the commit"));
        assert_eq!(
            Answer::Committed,
            finished(rt, &waiter, "the waiting call, rerun after the commit")
        );
    });
    assert_eq!(
        vec!["{ id: a.key(1), v: 2 }", "{ id: a.key(2), v: 0 }"],
        rows
    );
}

/// On one worker, the idle limit ends an interactive transaction whose read holds it with no
/// capacity, releasing a call of another session that waits on its write, and a Commit queued
/// behind the read is answered `TransactionExpired` once the read is dropped.
#[test]
fn the_idle_limit_ends_a_transaction_held_by_a_read_at_zero_capacity() {
    let rows = one_worker(32, |rt, a, b| {
        let (t, waiter) = written(rt, (a, b), 2);
        let hold = a.request(t, Kind::Hold, 2).expect("the read is admitted");
        let commit = a
            .request(t, Kind::Commit, 2)
            .expect("the commit is admitted");
        sleep(rt, &mut rt.io(), Duration::from_secs(61));
        assert_eq!(
            Answer::Committed,
            finished(rt, &waiter, "the call the expiry released")
        );
        assert_eq!(
            None,
            answered(&commit, &mut None),
            "the commit waits behind the read"
        );
        drop(hold);
        assert_eq!(
            Answer::Failed(Error::Rejected {
                reason: RejectReason::TransactionExpired {
                    limit: Duration::from_secs(60),
                    idle: true,
                },
            }),
            finished(rt, &commit, "the commit of the expired transaction")
        );
    });
    assert_eq!(
        vec!["{ id: a.key(1), v: 0 }", "{ id: a.key(2), v: 1 }"],
        rows
    );
}

/// Returns the completion of task `task`, waiting a millisecond at a time up to 500, its
/// batches drained.
fn completed(rt: &SimRuntime, task: &Task<SimRuntime>, what: &str) -> Completion {
    for _ in 0..500 {
        match task.observe(Waker::noop()) {
            Observation::Pending => sleep(rt, &mut rt.io(), Duration::from_millis(1)),
            Observation::End => task.drained(),
            Observation::Done(c) => return c,
            Observation::Layout(_) | Observation::Batch(_) => {}
        }
    }
    panic!("{what} has no completion");
}

/// A Commit carrying a request id that committed, resent, returns the completion it committed
/// with and commits nothing again; the same number on the Commit of another transaction is
/// refused `RequestReused`, and a new number on the Commit of a transaction that no longer
/// exists is refused `UnknownTransaction`.
#[test]
fn a_resent_commit_returns_its_completion_and_commits_once() {
    let client = *b"registry-client1";
    let id = |n| RequestId::new(client, n).expect("a client id is not all zeros");
    let rows = one_worker(33, |rt, a, _| {
        let begun = |what| {
            let begin = a.begin().expect("a Begin is admitted");
            (0..500)
                .find_map(|_| {
                    let id = answered_begin(&begin);
                    sleep(rt, &mut rt.io(), Duration::from_millis(1));
                    id
                })
                .unwrap_or_else(|| panic!("{what} has no answer"))
        };
        let t = begun("the Begin");
        let write = a.request(t, Kind::Write, 1).expect("the write is admitted");
        assert_eq!(Answer::Provisional(None), finished(rt, &write, "the write"));
        let commit = |txn, n| a.session.commit(txn, None, Some(id(n)));
        let first = commit(t, 1).expect("the commit is admitted");
        let first = completed(rt, &first, "the commit");
        assert!(
            matches!(first, Completion::Committed { attempts: 1, .. }),
            "the commit commits: {first:?}"
        );
        let again = commit(t, 1).expect("the resent commit is admitted");
        assert_eq!(first, completed(rt, &again, "the resent commit"));
        let other = begun("the second Begin");
        let reused = Error::Rejected {
            reason: RejectReason::RequestReused,
        };
        adtb_testkit::refused_as(
            commit(other, 1).map(drop),
            &reused,
            "the request number was reused",
        );
        adtb_testkit::refused_as(commit(t, 2).map(drop), &unknown(), "no such transaction");
    });
    assert_eq!(
        vec!["{ id: a.key(1), v: 1 }", "{ id: a.key(2), v: 0 }"],
        rows
    );
}

#[path = "registry_overlap.rs"]
mod overlap;

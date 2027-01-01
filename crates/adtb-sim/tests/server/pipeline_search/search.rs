//! Contract: requests of one interactive transaction sent without waiting for each other are
//! answered, and leave their transaction, as when each is sent once the one before it has ended.
//! A call that is refused, fails or is stopped leaves the rows, the temp relations and, when it is
//! answered `Cancelled`, the version as they were. A model that runs the requests one after another
//! gives every answer; a request stopped where the clients cannot see how far it came leaves the
//! model in each state it may have left. Four facts of each request agree with one of them: its one
//! answer, what its transaction keeps, the record of its request number and its rows of the audit.
//! They are read once every request has ended, after a shutdown or a fatal failure of the log from
//! the database opened again.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Clock, FatalIo, IoError, OpKind, ThreadId, Threads};
use adtb::{
    CallOptions, Capability, ConflictOn, Database, Error, Log, Observation, OpenOptions, Pins,
    Position, RejectReason, RequestId, RetryReason, RoleBinding, RoleSession, Task, TaskOptions,
    TxnId, TxnOptions, Value,
};
use adtb_lang::schema::Committed;
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_simkit::api::{query, results};
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};

use crate::server_adhoc::reads_schema;
use crate::server_authority::bundle;
use crate::switch_waits::{Answered, Files, call};

use super::model::{Answer, Audited, Halt, IDLE, Item, Life, Past, Request, State, Stop, TEMPS};
use super::model::{alone, denied, left, shut_down, stopped_by, storage};
use super::{APP, STOOD, answer, answered, begun, rejected};

/// The relation the writes outside a transaction insert into.
const BESIDE: &str = "add type Other = { id: Key b, v: I64 }
add relation b : Other key id generate sequence
";

const GRANTS: &str = "module app
grant read a to clerk
grant insert a to clerk
grant update a to clerk
grant insert b to clerk
";

const CALLS: &str = "import app
query v (n: I64) -> Set I64 = from x in a where x.v != n select x.v
";

/// The transactions of a seed, those of one that halts the database and of one that switches it, and
/// the most batches of each and requests of a batch.
const TXNS: usize = 20;
const HALTS: usize = 2;
const SWITCHES: usize = 4;
pub(super) const BATCHES: u64 = 4;
const BATCH: u64 = 5;

/// What a transaction is drawn to meet, whatever else its draw holds: a case the search has a floor
/// for that a draw alone seldom meets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Aim {
    /// Each batch declares a temp relation, reads it and declares it again.
    Declares,
    /// Each batch declares a temp relation in a text that fails and reads it in the next, and each
    /// other text that waits on no row fails.
    Fails,
    /// The first text of each batch ends the session.
    Terminates,
    /// The first text of each batch takes the role's grants.
    Revokes,
    /// Each text is cancelled at once.
    Cancels,
    /// Each batch starts with a write beside the transaction, cancelled at once.
    KeepsOut,
    /// Nothing stops it, and it rolls back.
    RollsBack,
    /// Its last batch sends its Commit twice, each cancelled at once.
    Commits,
    /// Each batch waits on a row another transaction then commits.
    Conflicts,
    /// Its limit passes while a text of it waits on a row.
    Expires,
    /// The texts of each batch are stopped by a limit, as an idle stream, by a deadline and by a
    /// drop, in turn.
    Stops,
    /// The database halts under its first batch, which waits on a row and holds its Commit.
    Halts,
}

impl Aim {
    /// Returns whether it is met by a text that waits on a row.
    fn waits(self) -> bool {
        matches!(
            self,
            Aim::Conflicts | Aim::Halts | Aim::Expires | Aim::Stops
        )
    }
}

/// How soon a request with an aim is stopped by the clock.
const SOON: Duration = Duration::from_micros(20);

/// The aims of the first transactions of a seed, those after them drawn freely.
const AIMS: [Aim; 16] = [
    Aim::Declares,
    Aim::Expires,
    Aim::RollsBack,
    Aim::Stops,
    Aim::Commits,
    Aim::Terminates,
    Aim::Conflicts,
    Aim::Revokes,
    Aim::KeepsOut,
    Aim::Declares,
    Aim::Fails,
    Aim::Cancels,
    Aim::RollsBack,
    Aim::Stops,
    Aim::Conflicts,
    Aim::Commits,
];

/// The most turns the engine has before a request is stopped.
const TURNS: u64 = 250;

/// The role whose requests the search sends.
pub(super) const CLERK: &str = "clerk";

/// The grants of [`CLERK`] a [`Stop::Revoke`] takes besides `adhoc`.
pub(super) const CALLED: &str = "call calls-1.0";

const CLIENT: [u8; 16] = *b"pipeline-client!";

/// The number a call that committed before the transactions carried.
const REUSED: u64 = 1;

/// How often the search met each case.
#[derive(Clone, Copy, Debug, Default)]
struct Met {
    /// Texts that read a temp relation a request sent in the same batch declared.
    relied: usize,
    /// Texts refused for a temp relation a stopped or failed request of the batch declared.
    orphaned: usize,
    redeclared: usize,
    mixed: usize,
    failed: usize,
    cancelled: usize,
    unseen: usize,
    terminated: usize,
    denied: usize,
    deadline: usize,
    limited: usize,
    conflicted: usize,
    /// Each Commit and each Rollback that ended a transaction, and those of them asked to stop.
    committed: usize,
    rolled_back: usize,
    unstopped: usize,
    /// Requests behind the end of their transaction, and numbered ones a record answered.
    behind: usize,
    resent: usize,
    /// Each Commit sent again while the first ran, and each text under the number of another.
    joined: usize,
    reused: usize,
    expired: usize,
    idle: usize,
    /// Requests that ran when asked to stop just before each [`Halt`], answered as asked and
    /// otherwise.
    beat: [usize; 2],
    outrun: [usize; 2],
    /// The calls a migration stopped at its door as it switched, and those cancelled there before.
    switched: usize,
    withdrawn: usize,
    /// Requests a shutdown and a fatal failure answered.
    shut: usize,
    fatal: usize,
    /// The writes beside the transaction answered with End, and with an error.
    beside: usize,
    kept_out: usize,
    /// Transactions judged.
    judged: usize,
}

impl Met {
    /// Count the answer `got` of a request that ran when `stop` stopped it, just before the
    /// database halted.
    fn raced(&mut self, stop: Stop, past: Past, got: &Answer) {
        let Some(halt) = past.halted else { return };
        if halt == Halt::Switch {
            let cancelled = rejected(RejectReason::Cancelled);
            self.withdrawn += usize::from(*got == Answer::Failed(cancelled));
            return;
        }
        match got {
            Answer::Failed(e) if stopped_by(e, stop, past) => self.beat[halt as usize] += 1,
            Answer::Ended { .. } | Answer::Failed(_) => self.outrun[halt as usize] += 1,
            Answer::Refused(_) | Answer::Unseen => {}
        }
    }
}

impl Sent {
    /// Returns whether it is a write beside the transaction.
    fn beside(&self) -> bool {
        matches!(self.request, Request::Alone(..))
    }

    /// Returns whether it has yet to end or to form a result, discarding the layout it formed.
    fn runs(&self) -> bool {
        let task = self.task.as_ref().and_then(|t| t.as_ref().ok());
        task.is_some_and(runs)
    }
}

fn runs(task: &Task<SimRuntime>) -> bool {
    matches!(task.observe(Waker::noop()), Observation::Pending)
}

/// A connection of a role: its session, bound to the registration.
pub(super) struct Conn {
    pub(super) session: RoleSession<SimRuntime>,
    pub(super) binding: RoleBinding<SimRuntime>,
}

/// A request of the transaction or a write beside it, with the answer its client got.
struct Asked {
    request: Request,
    stop: Stop,
    got: Answer,
    /// The position and the attempts its End carries.
    at: Option<(Position, u32)>,
    /// Each way a write beside the transaction may have ended, empty for a request of it.
    ways: Vec<(bool, Audited)>,
}

/// A way the requests answered so far may have gone: the state they left, and what each left in
/// the audit.
#[derive(Clone, Debug, PartialEq)]
struct Way {
    state: State,
    audited: Vec<Audited>,
}

/// One transaction as its client saw it, to be read against the database once its requests have
/// ended.
struct Book {
    what: String,
    id: TxnId,
    /// The last row of the audit before it.
    since: String,
    /// The rows that stand without it.
    before: BTreeMap<i64, i64>,
    ways: Vec<Way>,
    asked: Vec<Asked>,
    /// Whether the database halted under it, which leaves its transaction unknown.
    halted: bool,
    /// Whether the clerk has lost its grants, which a fatal failure leaves so.
    revoked: bool,
}

/// The rows of the audit a request left: the outcome of each `Call` row and the number of `Denied`
/// ones.
#[derive(Debug, Default)]
struct Found {
    calls: Vec<String>,
    denied: usize,
}

/// A request sent and not yet answered.
struct Sent {
    request: Request,
    stop: Stop,
    /// `None` once its owner dropped it.
    task: Option<Result<Task<SimRuntime>, Error>>,
    /// Whether it ran when it was stopped, just before the database halted.
    asked: Option<bool>,
}

struct Case {
    rt: SimRuntime,
    db: Option<Database<SimRuntime>>,
    rng: Rng,
    /// The number the next row holds, and that the next request carries.
    next: i64,
    met: Met,
    /// The migrations its switches apply, and how many the database holds.
    files: Files,
    version: usize,
    aim: Option<Aim>,
}

/// A migration asked for beside requests: its thread and its answer.
struct Switch {
    thread: ThreadId,
    applied: Answered,
    /// The schema the database was at before it.
    before: Arc<Committed>,
    /// Whether the writes beside it are stopped only once it has switched the database.
    late: bool,
}

/// Run `call` on the database a failed write of its log stops, and require it to raise that
/// failure.
pub(crate) fn meets_the_stop(call: impl FnOnce()) {
    let raised = catch_unwind(AssertUnwindSafe(call)).expect_err("the call meets the stop");
    let failure = raised.downcast_ref::<FatalIo>();
    assert_eq!(Some(IoError::Failed), failure.map(FatalIo::cause));
}

fn number(n: u64) -> RequestId {
    RequestId::new(CLIENT, n).expect("a client id is not all zeros")
}

fn hash(bytes: &[u8]) -> String {
    let hex: Vec<String> = (blake3::hash(bytes).as_bytes().iter())
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("0x{}", hex.concat())
}

fn printed(at: Position) -> String {
    format!(
        "Position {{ epoch: {}, lsn: {}, history: {} }}",
        at.epoch, at.lsn, at.history
    )
}

/// Returns the key of the last row of the audit.
fn last_audited(db: &Database<SimRuntime>) -> String {
    let last = query(db, "max(a.seq for a in catalog::audit)").concat();
    let key: String = last.chars().filter(char::is_ascii_digit).collect();
    format!("catalog::audit.key({key})")
}

fn ints(db: &Database<SimRuntime>, text: &str) -> Vec<i64> {
    let mut all: Vec<i64> = (query(db, text).iter())
        .map(|v| v.parse().expect("an integer"))
        .collect();
    all.sort_unstable();
    all
}

/// Open the database of the search on `rt`, creating it with its role and grants when `rt` holds
/// no file.
pub(super) fn served(rt: &SimRuntime) -> Database<SimRuntime> {
    let schema = format!("{APP}{BESIDE}");
    let at = |log: &[&str], registrations| {
        let opts = OpenOptions {
            registrations,
            ..options(2)
        };
        opened(rt, FILE, &Log::new(log.iter().copied()), &opts)
    };
    if rt.files().is_empty() {
        let db = at(&[&schema], Vec::new());
        let authority = db.role_authority();
        authority.create_role(CLERK).expect("the role");
        reads_schema(&db, CLERK);
        results(&db, "set setting TransactionLimit = { limit: None }");
        db.close().expect("the database closes");
    }
    let log = [&schema, GRANTS];
    at(&log, vec![bundle("calls-1.0", &log, CALLS)])
}

/// Give the clerk the grants [`Stop::Revoke`] takes.
pub(super) fn grant(db: &Database<SimRuntime>) {
    let authority = db.role_authority();
    (authority.grant_capability(CLERK, Capability::Adhoc, false)).expect("adhoc");
    let owner = authority.session("owner").expect("a session");
    (authority.grant(&owner, &format!("grant {CALLED} to {CLERK}"))).expect("the call grant");
}

impl Conn {
    pub(super) fn new(db: &Database<SimRuntime>, role: &str) -> Conn {
        let authority = db.role_authority();
        let session = authority.session(role).expect("a session");
        let binding = authority.bind(&session, "calls-1.0", &Pins::default());
        Conn {
            binding: binding.expect("it binds"),
            session,
        }
    }

    fn begin(&self, rt: &SimRuntime) -> TxnId {
        let task = self.binding.begin(&TxnOptions::default());
        begun(rt, &task.expect("a Begin is admitted"))
    }

    fn send(
        &self,
        rt: &SimRuntime,
        id: TxnId,
        r: &Request,
        stop: Stop,
    ) -> Result<Task<SimRuntime>, Error> {
        let (deadline, limit) = match stop {
            Stop::Deadline(d) => (Some(rt.wall() + d), None),
            Stop::Limit(l) => (None, Some(l)),
            _ => (None, None),
        };
        let mut opts = TaskOptions {
            call: CallOptions {
                deadline,
                limit,
                ..CallOptions::default()
            },
            ..TaskOptions::default()
        };
        let text = r.text().unwrap_or_default();
        match r {
            Request::Text(..) => self.binding.submit_text_in(id, &text, &[], opts),
            Request::Registered(n) => self.binding.submit_in(id, 1, vec![Value::Int(*n)], opts),
            Request::Commit(n) => self.binding.commit(id, None, n.map(number)),
            Request::Rollback => self.binding.rollback(id),
            Request::Alone(_, n) | Request::Reused(_, n) => {
                opts.request = Some(number(*n));
                self.session.submit_text(&text, &[], opts)
            }
        }
    }
}

impl Book {
    /// Read the facts of each request in `db`, whose requests have ended, and require them to be
    /// those of one way they may have gone; then send each numbered request again and require the
    /// answer its record gives. Returns how many requests were answered from a record.
    fn judge(&self, rt: &SimRuntime, db: &Database<SimRuntime>) -> usize {
        let what = &self.what;
        let found = self.found(db);
        let line = |n: usize| {
            let (a, f) = (&self.asked[n], &found[n]);
            let (r, s, got) = (&a.request, &a.stop, &a.got);
            format!("{r:?} with {s:?} answered {got:?}, audited {f:?}")
        };
        let all = || {
            let lines: Vec<String> = (0..found.len()).map(line).collect();
            format!("{what}:\n{}\nof {:#?}", lines.join("\n"), self.ways)
        };
        let mut ways: Vec<&Way> = self.ways.iter().collect();
        for (n, f) in found.iter().enumerate() {
            if !self.asked[n].ways.is_empty() {
                continue;
            }
            ways.retain(|w| w.audited[n].holds(&f.calls, f.denied));
            assert!(!ways.is_empty(), "{what}, {}; {}", line(n), all());
        }
        let kept = ints(db, "from x in a select x.v");
        ways.retain(|w| w.state.left_in(&self.before).iter().eq(&kept));
        assert!(!ways.is_empty(), "{kept:?} stand after {}", all());
        let commits: Vec<String> = query(
            db,
            &format!(
                "from c in catalog::audit.Commit where c.seq > {} and c.role == \"{CLERK}\" \
                 select {{ p: c.position, o: c.origin }}",
                self.since
            ),
        );
        let committed: Vec<&str> = (commits.iter())
            .filter_map(|row| row.strip_suffix(", o: Interactive }"))
            .filter_map(|row| row.strip_prefix("{ p: "))
            .collect();
        let records = self.records(db);
        let mut again = 0;
        for n in self.numbers() {
            let found = records.get(&n);
            ways.retain(|w| (w.state.life == Life::Committed(Some(n))) == found.is_some());
            again += usize::from(found.is_some());
        }
        ways.retain(|w| committed.len() == usize::from(w.state.wrote()));
        assert!(
            !ways.is_empty(),
            "Commit rows {committed:?}, records {records:?} of {}",
            all()
        );
        for a in self.asked.iter().filter(|a| a.request.ends()) {
            let ended = matches!(a.got, Answer::Ended { .. });
            let commits = matches!(a.request, Request::Commit(_));
            assert_eq!(ended && commits, a.at.is_some(), "{}", all());
            let Some((at, attempts)) = a.at else { continue };
            assert_eq!(1, attempts, "{what}");
            let at = printed(at);
            assert!(
                committed.iter().all(|c| *c == at),
                "{at}, {committed:?}, {what}"
            );
            if let Request::Commit(Some(n)) = a.request {
                assert_eq!(Some(&(at, 1)), records.get(&n), "{what}");
            }
        }
        self.judge_beside(db, &found, &commits, &records);
        again + self.resend(rt, db, &records)
    }

    /// Require each write beside the transaction to have its row, its audit rows and its record,
    /// or none of them, as one way it may have ended says.
    fn judge_beside(
        &self,
        db: &Database<SimRuntime>,
        found: &[Found],
        commits: &[String],
        records: &BTreeMap<u64, (String, u32)>,
    ) {
        let rows = ints(db, "from x in b select x.v");
        for (a, f) in self.asked.iter().zip(found) {
            let Request::Alone(v, n) = a.request else {
                continue;
            };
            let text = a.request.text().unwrap_or_default();
            let origin = format!("AdHoc {{ text: {} }}", hash(text.as_bytes()));
            let committed: Vec<&str> = (commits.iter())
                .filter_map(|row| row.strip_suffix(&format!(", o: {origin} }}")))
                .filter_map(|row| row.strip_prefix("{ p: "))
                .collect();
            let standing = rows.iter().filter(|r| **r == v).count();
            let record = records.get(&n);
            let what = format!(
                "{}: {:?} with {:?} answered {:?}, {standing} rows, audited {f:?}, recorded \
                 {record:?}, Commit rows {committed:?}",
                self.what, a.request, a.stop, a.got
            );
            let kept = record.is_some();
            assert_eq!(usize::from(kept), standing, "{what}");
            assert_eq!(
                record.map(|(at, _)| at.as_str()),
                committed.first().copied(),
                "{what}"
            );
            assert!(committed.len() <= 1, "{what}");
            let fits =
                |(k, audited): &(bool, Audited)| *k == kept && audited.holds(&f.calls, f.denied);
            assert!(a.ways.iter().any(fits), "{what}");
            assert_eq!(
                matches!(a.got, Answer::Ended { .. }),
                a.at.is_some(),
                "{what}"
            );
            if let Some((at, attempts)) = a.at {
                assert_eq!(Some(&(printed(at), attempts)), record, "{what}");
            }
        }
    }

    /// Send each numbered request again and require the answer its record gives: that of a
    /// request that committed, else the outcome of running it now.
    fn resend(
        &self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        records: &BTreeMap<u64, (String, u32)>,
    ) -> usize {
        let by = Conn::new(db, CLERK);
        let mut replayed = 0;
        let numbered = |r: &Request| match r {
            Request::Commit(Some(n)) | Request::Alone(_, n) => Some(*n),
            _ => None,
        };
        let mut sent = BTreeSet::new();
        for a in &self.asked {
            let Some(n) = numbered(&a.request).filter(|n| sent.insert(*n)) else {
                continue;
            };
            let what = format!("{}: {:?} sent again", self.what, a.request);
            let (got, at) = match by.send(rt, self.id, &a.request, Stop::Never) {
                Err(e) => (Answer::Failed(e), None),
                Ok(task) => answered(rt, &task),
            };
            let done = Answer::Ended {
                rows: Vec::new(),
                cut: false,
            };
            let record = records.get(&n);
            replayed += usize::from(record.is_some());
            if record.is_none() && a.request.ends() {
                let unknown = rejected(RejectReason::UnknownTransaction);
                let fits = |w: &Way| match (w.state.after(&a.request).0, &got) {
                    (_, Answer::Failed(got)) if self.halted => unknown == *got,
                    (Err(e), Answer::Failed(got)) => e == *got,
                    _ => false,
                };
                assert!(self.ways.iter().any(fits), "{what} answers {got:?}");
                continue;
            }
            assert_eq!(done, got, "{what}");
            if let Some(record) = record {
                let at = at.map(|(at, attempts)| (printed(at), attempts));
                assert_eq!(Some(record), at.as_ref(), "{what}");
            }
        }
        let rows = ints(db, "from x in b where x.v > 0 select x.v");
        let mut want: Vec<i64> = (self.asked.iter())
            .filter_map(|a| match a.request {
                Request::Alone(v, _) => Some(v),
                _ => None,
            })
            .collect();
        want.sort_unstable();
        assert_eq!(
            want, rows,
            "{}: each write once after its resend",
            self.what
        );
        replayed
    }

    /// Returns the numbers the transaction's Commits carry.
    fn numbers(&self) -> BTreeSet<u64> {
        (self.asked.iter())
            .filter_map(|a| match a.request {
                Request::Commit(n) => n,
                _ => None,
            })
            .collect()
    }

    /// Returns the position and the attempts of each recorded request, by its number.
    fn records(&self, db: &Database<SimRuntime>) -> BTreeMap<u64, (String, u32)> {
        let field = |f: &str| {
            query(
                db,
                &format!("from r in catalog::requests select {{ n: r.number, f: r.{f} }}"),
            )
        };
        let split = |row: &String| {
            let row = (row.strip_prefix("{ n: ")).and_then(|r| r.strip_suffix(" }"));
            let (n, f) = (row.and_then(|r| r.split_once(", f: "))).expect("a number and a field");
            (n.parse::<u64>().expect("a number"), f.to_owned())
        };
        let mut attempts: BTreeMap<u64, String> = field("attempts").iter().map(split).collect();
        (field("position").iter().map(split))
            .map(|(n, at)| {
                let attempts = attempts.remove(&n).expect("a record has attempts");
                (n, (at, attempts.parse().expect("a number of attempts")))
            })
            .collect()
    }

    /// Returns the rows of the audit each request left. Panics on a row of the clerk no request
    /// accounts for.
    fn found(&self, db: &Database<SimRuntime>) -> Vec<Found> {
        let rows = |ctor: &str, fields: &str| {
            query(
                db,
                &format!(
                    "from c in catalog::audit.{ctor} where c.seq > {} and c.role == \"{CLERK}\" \
                     select {{ s: c.seq, o: c.origin{fields} }}",
                    self.since
                ),
            )
        };
        let origins: Vec<(String, String)> = (self.asked.iter())
            .map(|a| match (&a.request, a.request.text()) {
                (Request::Registered(n), _) => (
                    "Registered { bundle: \"calls-1.0\", query: 1 }".to_owned(),
                    hash(&n.to_le_bytes()),
                ),
                (_, Some(text)) => (
                    format!("AdHoc {{ text: {} }}", hash(text.as_bytes())),
                    hash(b""),
                ),
                _ => (String::new(), String::new()),
            })
            .collect();
        let mut found: Vec<Found> = origins.iter().map(|_| Found::default()).collect();
        for row in rows("Call", ", a: c.args, r: c.outcome") {
            let (head, outcome) = row.split_once(", r: ").expect("a row holds its outcome");
            let own = |(o, a): &(String, String)| head.ends_with(&format!("o: {o}, a: {a}"));
            let n = origins.iter().position(own);
            let n = n.unwrap_or_else(|| panic!("{}: no request left {row}", self.what));
            let outcome = outcome.strip_suffix(" }").expect("a record");
            found[n].calls.push(outcome.to_owned());
        }
        for row in rows("Denied", "") {
            let of: Vec<usize> = (0..origins.len())
                .filter(|n| row.ends_with(&format!("o: {} }}", origins[*n].0)))
                .collect();
            let bare = |n: &&usize| found[**n].denied == 0 && found[**n].calls.is_empty();
            let refused =
                |n: &&usize| matches!(&self.asked[**n].got, Answer::Failed(e) if denied(e));
            let unseen = |n: &&usize| self.asked[**n].got == Answer::Unseen;
            let n = (of.iter().filter(bare).find(refused))
                .or_else(|| of.iter().filter(bare).find(unseen))
                .or(of.first());
            let n = *n.unwrap_or_else(|| panic!("{}: no request left {row}", self.what));
            found[n].denied += 1;
        }
        found
    }
}

impl Case {
    fn db(&self) -> &Database<SimRuntime> {
        self.db.as_ref().expect("the database is open")
    }

    fn turns(&self, n: u64) {
        (0..n).for_each(|_| self.rt.yield_now());
    }

    fn drawn(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    fn numbered(&mut self) -> u64 {
        self.drawn().unsigned_abs()
    }

    fn revoke(&self) {
        let authority = self.db().role_authority();
        (authority.revoke_capability(CLERK, Capability::Adhoc)).expect("adhoc");
        let owner = authority.session("owner").expect("a session");
        let text = format!("revoke {CALLED} from {CLERK}");
        (authority.revoke(&owner, &text)).expect("the call grant");
    }

    /// Draw a text that mostly names what `known` says the transaction declared, waiting on `row`
    /// when it `waits`.
    fn text(&mut self, known: &mut BTreeSet<usize>, waits: Option<i64>) -> Vec<Item> {
        let mut items = Vec::new();
        if self.aim == Some(Aim::Fails) && waits.is_none() {
            return vec![Item::Fail];
        }
        if let Some(row) = waits.filter(|_| self.rng.below(3) != 0) {
            return vec![Item::Bump(row, self.drawn()), Item::ReadAll];
        }
        let t = self.rng.below(TEMPS.len() as u64) as usize;
        if !known.contains(&t) || self.rng.below(8) == 0 {
            items.push(Item::Declare(t));
            known.insert(t);
        }
        for _ in 0..=self.rng.below(3) {
            let t = match self.rng.below(10) {
                0 => self.rng.below(TEMPS.len() as u64) as usize,
                _ => *self.rng.pick(&known.iter().copied().collect::<Vec<_>>()),
            };
            items.push(match self.rng.below(12) {
                0..=3 => Item::Fill(t, self.drawn()),
                4..=7 => Item::Read(t),
                8 => Item::Clear(t),
                9 | 10 => Item::Insert(self.drawn()),
                _ => Item::ReadAll,
            });
        }
        if let Some(row) = waits {
            items.push(Item::Bump(row, self.drawn()));
            if self.rng.below(2) == 0 {
                items.push(Item::ReadAll);
            }
        }
        if self.rng.below(8) == 0 {
            items.push(Item::Fail);
        }
        items
    }

    /// Draw the end of a transaction: a Commit twice in three, half of them numbered.
    fn end(&mut self) -> Request {
        match self.aim {
            Some(Aim::RollsBack) => return Request::Rollback,
            Some(Aim::Commits | Aim::Halts) => return Request::Commit(Some(self.numbered())),
            _ => {}
        }
        match self.rng.below(6) {
            0 | 1 => Request::Rollback,
            2 | 3 => Request::Commit(None),
            _ => Request::Commit(Some(self.numbered())),
        }
    }

    /// Returns whether another transaction holds the row a batch waits on.
    fn holds(&mut self) -> bool {
        match self.aim {
            Some(Aim::RollsBack | Aim::Commits | Aim::Declares | Aim::Fails) => false,
            Some(aim) if aim.waits() => true,
            _ => self.rng.below(3) != 0,
        }
    }

    /// Returns what stops `r`, the request of its batch after `sent` others, for its transaction to
    /// meet what it aims at, `None` when the draw decides.
    fn aimed_stop(&self, r: &Request, waits: bool, sent: usize) -> Option<Stop> {
        let beside = matches!(r, Request::Alone(..));
        if matches!(r, Request::Reused(..)) {
            return None;
        }
        match self.aim? {
            Aim::RollsBack | Aim::Conflicts | Aim::Expires => Some(Stop::Never),
            Aim::Declares | Aim::Fails if !beside => Some(Stop::Never),
            Aim::Commits => Some(if r.ends() {
                Stop::Cancel(0)
            } else {
                Stop::Never
            }),
            Aim::Halts if r.ends() => Some(Stop::Cancel(0)),
            Aim::Halts if waits => Some(Stop::Never),
            Aim::Cancels if !beside && !r.ends() => Some(Stop::Cancel(0)),
            Aim::KeepsOut if beside => Some(Stop::Cancel(0)),
            Aim::Terminates if sent == 0 => Some(Stop::Terminate(0)),
            Aim::Revokes if sent == 0 => Some(Stop::Revoke(0)),
            Aim::Stops if beside || r.ends() => None,
            Aim::Stops if waits => Some(Stop::Limit(SOON)),
            Aim::Stops => Some(match sent % 3 {
                0 => Stop::Idle(0),
                1 => Stop::Deadline(SOON),
                _ => Stop::Drop(0),
            }),
            _ => None,
        }
    }

    /// Returns what stops `r`, sent after `sent` others of its batch.
    fn stop(&mut self, r: &Request, waits: bool, sent: usize) -> Stop {
        if let Some(aimed) = self.aimed_stop(r, waits, sent) {
            return aimed;
        }
        let turns = self.rng.below(match r {
            Request::Alone(..) => TURNS / 16,
            _ => TURNS,
        });
        let short = Duration::from_micros(1 + self.rng.below(3000));
        if r.ends() {
            return match self.rng.below(3) {
                0 => Stop::Cancel(turns / 32),
                1 => Stop::Drop(turns / 32),
                _ => Stop::Never,
            };
        }
        if matches!(r, Request::Reused(..)) {
            return Stop::Never;
        }
        match self.rng.below(20) {
            0..=3 => Stop::Cancel(turns / 4),
            4 => Stop::Terminate(turns),
            5 | 6 => Stop::Deadline(short),
            7..=12 if waits => Stop::Limit(short),
            13 | 14 => Stop::Drop(turns),
            15 => Stop::Revoke(turns),
            16 | 17 => Stop::Idle(turns / 4),
            _ => Stop::Never,
        }
    }

    /// Stop `task`, a request of `by`, as `stop` says, a drop left to the caller, once the engine
    /// has had its turns. Only the task is left to stop once the database has halted. Returns
    /// whether it then ran.
    fn stopped(
        &self,
        by: &Conn,
        stop: Stop,
        task: Option<&Task<SimRuntime>>,
        past: &mut Past,
    ) -> bool {
        let after = |turns| {
            self.turns(turns);
            task.is_some_and(runs)
        };
        match stop {
            Stop::Cancel(turns) => {
                let ran = after(turns);
                task.into_iter().for_each(Task::cancel);
                ran
            }
            Stop::Idle(turns) => {
                let ran = after(turns);
                task.into_iter().for_each(|t| t.expire_idle(IDLE));
                ran
            }
            Stop::Drop(turns) => after(turns),
            Stop::Terminate(turns) if !past.terminated && past.halted.is_none() => {
                let ran = after(turns);
                let key = by.session.id();
                let text = format!("terminate session sys::sessions.key({key})");
                results(self.db(), &text);
                past.terminated = true;
                ran
            }
            Stop::Revoke(turns) if !past.revoked && past.halted.is_none() => {
                let ran = after(turns);
                self.revoke();
                past.revoked = true;
                ran
            }
            Stop::Never
            | Stop::Terminate(_)
            | Stop::Revoke(_)
            | Stop::Deadline(_)
            | Stop::Limit(_) => false,
        }
    }

    /// Stop at once each of `sent` its owner is to stop, and half of those it is not, a session only
    /// when `terminates`.
    fn stop_now(
        &mut self,
        by: &Conn,
        sent: &mut VecDeque<Sent>,
        past: &mut Past,
        terminates: bool,
    ) {
        for s in sent {
            if s.stop == Stop::Never && self.rng.below(2) == 0 {
                s.stop = Stop::Cancel(0);
            }
            let now = match s.stop {
                Stop::Cancel(_) => Stop::Cancel(0),
                Stop::Idle(_) => Stop::Idle(0),
                Stop::Drop(_) => {
                    s.asked = Some(s.runs());
                    s.task.take_if(|t| t.is_ok());
                    continue;
                }
                Stop::Terminate(_) if terminates => Stop::Terminate(0),
                _ => continue,
            };
            let task = s.task.as_ref().and_then(|t| t.as_ref().ok());
            s.asked = Some(self.stopped(by, now, task, past));
        }
    }

    /// End the database as `halt` says with the requests `sent` still running, half the time once
    /// their owner has stopped those it stops, and close it.
    fn halt(&mut self, by: &Conn, halt: Halt, sent: &mut VecDeque<Sent>, past: &mut Past) {
        let aimed = self.aim == Some(Aim::Halts);
        if !aimed {
            let turns = self.rng.below(2) * self.rng.below(TURNS / 2);
            self.turns(turns);
        }
        let fails_first = self.rng.below(2) == 0;
        let stops = aimed || self.rng.below(4) != 0;
        if halt == Halt::Fatal && fails_first {
            self.fail_the_log();
        }
        if stops {
            self.stop_now(by, sent, past, !fails_first);
        }
        if halt == Halt::Fatal {
            if !fails_first {
                self.fail_the_log();
            }
            let turns = self.rng.below(2) * self.rng.below(TURNS);
            self.turns(turns);
            meets_the_stop(|| drop(results(self.db(), "insert b { v: -1 }")));
        }
        let db = self.db.take().expect("the database is open");
        match halt {
            Halt::Shutdown => db.close().expect("the database closes"),
            Halt::Fatal => meets_the_stop(|| drop(db.close())),
            Halt::Switch => unreachable!("a migration leaves the database open"),
        }
        past.halted = Some(halt);
    }

    /// Ask for a migration with the requests `sent` still running and more writes beside them sent
    /// just before. The requests of the transaction come first, as the migration waits for its end.
    fn switch(&mut self, by: &Conn, id: TxnId, sent: &mut VecDeque<Sent>) -> Switch {
        let late = self.rng.below(4) != 0;
        for _ in 0..7 + self.rng.below(4) {
            let request = Request::Alone(self.drawn(), self.numbered());
            let turns = self.rng.below(TURNS);
            let stop = match self.rng.below(6) {
                0 | 1 => Stop::Cancel(turns),
                2 => Stop::Drop(turns),
                _ => Stop::Never,
            };
            let task = Some(by.send(&self.rt, id, &request, stop));
            sent.push_back(Sent {
                request,
                stop,
                task,
                asked: None,
            });
        }
        sent.make_contiguous().sort_by_key(Sent::beside);
        self.version += 1;
        let before = self.db().schema();
        let (db, apply) = (self.db().clone(), self.files.nth(self.version));
        self.files.sent(&self.rt);
        let (rt, applied) = (self.rt.clone(), Answered::default());
        let out = applied.clone();
        let thread = self.rt.spawn("the migration", move || {
            let done = call(&db, &apply);
            *out.lock().unwrap() = Some((done, rt.now()));
        });
        Switch {
            thread,
            applied,
            before,
            late,
        }
    }

    /// Wait until `switch` has switched the database, its door still shut, or has ended.
    fn await_moment(&self, switch: &Switch) {
        while switch.waits() && Arc::ptr_eq(&switch.before, &self.db().schema()) {
            self.rt.yield_now();
        }
    }

    fn fail_the_log(&self) {
        self.rt.plan(Plan::new().rule(
            Match::kinds([OpKind::Write, OpKind::Sync]).prefixed("app.adt-log"),
            Action::Fail(IoError::Failed),
        ));
    }

    /// Draw a batch of requests of the transaction, waiting on `row`, the last of them its `end`,
    /// some past it, and a write beside it. Once the transaction has declared a temp relation, one
    /// text in every third batch reads it alone.
    fn draw(&mut self, known: &mut BTreeSet<usize>, row: i64, end: bool) -> Vec<(Request, bool)> {
        let waits_at = if self.aim.is_some_and(Aim::waits) {
            0
        } else {
            self.rng.below(BATCH - 2)
        };
        let mut drawn = Vec::new();
        for n in 0..=self.rng.below(BATCH) {
            let waits = n == waits_at;
            let r = match self.rng.below(12) {
                0 if !waits => Request::Registered(self.drawn()),
                _ => {
                    let items = self.text(known, waits.then_some(row));
                    Request::Text(items, self.drawn())
                }
            };
            drawn.push((r, waits));
        }
        if let Some(&t) = known.first().filter(|_| self.rng.below(3) == 0) {
            drawn.push((Request::Text(vec![Item::Read(t)], self.drawn()), false));
        }
        let t = row as usize - 1;
        if self.aim == Some(Aim::Fails) {
            let orphan = Request::Text(vec![Item::Read(t)], self.drawn());
            drawn.insert(0, (orphan, false));
            let fails = Request::Text(vec![Item::Declare(t), Item::Fail], self.drawn());
            drawn.insert(0, (fails, false));
        }
        if self.aim == Some(Aim::Declares) {
            for item in [Item::Declare(t), Item::Read(t), Item::Declare(t)]
                .into_iter()
                .rev()
            {
                drawn.insert(0, (Request::Text(vec![item], self.drawn()), false));
            }
        }
        if self.aim == Some(Aim::KeepsOut) {
            drawn.insert(0, (Request::Alone(self.drawn(), self.numbered()), false));
        }
        if self.rng.below(2) == 0 {
            let at = self.rng.below(2) * self.rng.below(drawn.len() as u64 + 1);
            let r = Request::Alone(self.drawn(), self.numbered());
            drawn.insert(at as usize, (r, false));
        }
        if self.rng.below(4) == 0 {
            drawn.push((Request::Reused(self.drawn(), REUSED), false));
        }
        if end {
            let last = self.end();
            let behind = self.rng.below(3).min(drawn.len() as u64) as usize;
            drawn.insert(drawn.len() - behind, (last.clone(), false));
            match self.rng.below(5) {
                _ if self.aim == Some(Aim::Commits) => drawn.push((last, false)),
                0..=2 => drawn.push((last, false)),
                3 => {
                    let other = self.end();
                    drawn.push((other, false));
                }
                _ => {}
            }
        }
        drawn
    }

    /// Send a batch of requests of the transaction of `book` through `by` at once, the last ending
    /// it when `end`, stop some, halt the database when `halt`, and take the ways the requests may
    /// have gone past each answer. Returns what had happened to the session and the role.
    fn batch(
        &mut self,
        by: &Conn,
        book: &mut Book,
        row: i64,
        end: bool,
        halt: Option<Halt>,
    ) -> Past {
        let mut holder = self.holds().then(|| {
            let other = Conn::new(self.db(), "owner");
            let txn = other.begin(&self.rt);
            let write = Request::Text(vec![Item::Bump(row, 0)], 0);
            let task = (other.send(&self.rt, txn, &write, Stop::Never)).expect("it is sent");
            let rows = Vec::new();
            assert_eq!(Answer::Ended { rows, cut: false }, answer(&self.rt, &task));
            (other, txn)
        });
        let mut known: BTreeSet<usize> = (book.ways.iter())
            .flat_map(|w| w.state.temps.keys().copied())
            .collect();
        let mut sent: VecDeque<Sent> = VecDeque::new();
        for (request, waits) in self.draw(&mut known, row, end) {
            let stop = self.stop(&request, waits && holder.is_some(), sent.len());
            let task = by.send(&self.rt, book.id, &request, stop);
            let first = sent.iter().find(|s| s.request == request);
            let commit = matches!(request, Request::Commit(_));
            self.met.joined += usize::from(commit && first.is_some_and(Sent::runs));
            if self.rng.below(3) == 0 && self.aim.is_none() {
                let turns = self.rng.below(60);
                self.turns(turns);
            }
            sent.push_back(Sent {
                request,
                stop,
                task: Some(task),
                asked: None,
            });
        }
        let switches = halt == Some(Halt::Switch);
        let halts_at = usize::from(
            !switches && self.aim.is_none() && sent.len() > 1 && self.rng.below(4) == 0,
        );
        let mut switch = None;
        let mut past = Past {
            halting: halt,
            ..Past::default()
        };
        let mut lost = BTreeSet::new();
        let mut declared = BTreeSet::new();
        let mut settled = Vec::new();
        let mut n = 0;
        while !sent.is_empty() {
            match halt.filter(|_| n == halts_at) {
                Some(Halt::Switch) => {
                    switch = Some(self.switch(by, book.id, &mut sent));
                    past.halted = halt;
                }
                Some(halt) => self.halt(by, halt, &mut sent, &mut past),
                None => {}
            }
            if let Some(s) = &mut switch
                && sent.front().is_some_and(Sent::beside)
            {
                if let Some((other, txn)) = holder.take() {
                    self.let_go((&other, txn), row, book);
                }
                if std::mem::take(&mut s.late) {
                    self.await_moment(s);
                    self.stop_now(by, &mut sent, &mut past, false);
                }
            }
            let Some(next) = sent.pop_front() else { break };
            let Sent {
                request,
                stop,
                task,
                asked,
            } = next;
            let waits = matches!(&request, Request::Text(items, _) if items.iter().any(|i| matches!(i, Item::Bump(..))));
            let beside = matches!(request, Request::Alone(..));
            let ran = asked.unwrap_or_else(|| {
                let task = task.as_ref().and_then(|t| t.as_ref().ok());
                self.stopped(by, stop, task, &mut past)
            });
            let bounded = matches!(stop, Stop::Deadline(_) | Stop::Limit(_))
                || self.aim == Some(Aim::Expires);
            let at_door = ran && beside && switch.as_ref().is_some_and(Switch::waits);
            if waits
                && !bounded
                && (switches || past.halted.is_none())
                && let Some((other, txn)) = holder.take()
            {
                self.let_go((&other, txn), row, book);
            }
            let (got, at) = match task {
                None => (Answer::Unseen, None),
                Some(Err(e)) => (Answer::Refused(e), None),
                Some(Ok(task)) if matches!(stop, Stop::Drop(_)) => {
                    drop(task);
                    (Answer::Unseen, None)
                }
                Some(Ok(task)) => {
                    let got = answered(&self.rt, &task);
                    settled.push((n, task, got.clone()));
                    got
                }
            };
            self.met.unstopped += usize::from(ran && request.ends());
            if asked == Some(true) || at_door {
                self.met.raced(stop, past, &got);
            }
            self.met.switched += usize::from(switches && beside && got.shut_down());
            self.meet(&request, &got, &mut declared, &mut lost, book);
            book.take(request, stop, past, (got, at));
            n += 1;
        }
        if let Some((other, txn)) = holder.filter(|_| switches || past.halted.is_none()) {
            self.let_go((&other, txn), row, book);
        }
        if let Some(s) = switch {
            s.applied(&self.rt, &book.what);
        }
        for (n, task, (got, at)) in settled {
            let again = match (got, answered(&self.rt, &task)) {
                (Answer::Failed(e), (Answer::Failed(now), None)) => e == now,
                (Answer::Ended { cut, .. }, (Answer::Ended { cut: now, .. }, then)) => {
                    cut == now && at == then
                }
                _ => false,
            };
            assert!(again, "{}: request {n} is answered twice", book.what);
        }
        past
    }

    /// End the transaction `held` that wrote `row`, which a batch of `book` waits on: roll it back,
    /// or commit it, and then the transaction of `book` conflicts with it.
    fn let_go(&mut self, held: (&Conn, TxnId), row: i64, book: &mut Book) {
        let (by, txn) = held;
        let commits = self.aim == Some(Aim::Conflicts) || self.rng.below(5) != 0;
        let r = if commits {
            Request::Commit(None)
        } else {
            Request::Rollback
        };
        let task = by.send(&self.rt, txn, &r, Stop::Never);
        let (rows, cut) = (Vec::new(), false);
        let got = answer(&self.rt, &task.expect("the end is admitted"));
        assert_eq!(Answer::Ended { rows, cut }, got, "{}", book.what);
        if commits {
            let conflict = Error::Retry {
                reason: RetryReason::Serialization {
                    txn: book.id,
                    on: ConflictOn::Relation("app::a.Item".to_owned()),
                },
            };
            book.before.insert(row, 0);
            for w in &mut book.ways {
                w.state.taken = Some((row, conflict.clone()));
            }
        }
    }
}

impl Switch {
    /// Returns whether it has yet to end.
    fn waits(&self) -> bool {
        self.applied.lock().unwrap().is_none()
    }

    /// Wait for it to end and require it to have applied.
    fn applied(self, rt: &SimRuntime, what: &str) {
        rt.join(self.thread);
        let done = self.applied.lock().unwrap().take().map(|(done, _)| done);
        assert_eq!(Some(Ok(())), done, "{what}: the migration");
    }
}

impl Book {
    /// Take the answer `got` of `request`, stopped by `stop` after `past`. Panics when no way the
    /// requests before it went gives it.
    fn take(
        &mut self,
        request: Request,
        stop: Stop,
        past: Past,
        (got, at): (Answer, Option<(Position, u32)>),
    ) {
        let what = &self.what;
        let mut own = Vec::new();
        if matches!(request, Request::Alone(..)) {
            own = alone(stop, past, &got);
            assert!(
                !own.is_empty(),
                "{what}, {request:?} with {stop:?} answered {got:?}"
            );
            for w in &mut self.ways {
                w.audited.push(Audited::Nothing);
            }
        } else if matches!(request, Request::Reused(..)) {
            let reused = rejected(RejectReason::RequestReused);
            assert_eq!(Answer::Refused(reused.clone()), got, "{what}, {request:?}");
            for w in &mut self.ways {
                w.audited.push(Audited::Call(Some(reused.clone())));
            }
        } else {
            let mut next: Vec<Way> = Vec::new();
            for w in &self.ways {
                for (state, row) in left(&w.state, &request, stop, past, &got) {
                    let mut audited = w.audited.clone();
                    audited.push(row);
                    let way = Way { state, audited };
                    if !next.contains(&way) {
                        next.push(way);
                    }
                }
            }
            assert!(
                !next.is_empty(),
                "{what}, {request:?} with {stop:?} after {past:?} answered {got:?}, which no \
                 state it may have met gives: {:#?}",
                self.ways
            );
            self.ways = next;
        }
        self.asked.push(Asked {
            request,
            stop,
            got,
            at,
            ways: own,
        });
    }

    fn over(&self) -> bool {
        self.ways.iter().all(|w| w.state.life != Life::Open)
    }
}

impl Case {
    /// Count what `r` answered `got` met, `declared` the temp relations the
    /// batch declared and `lost` those of its declarations that left none.
    fn meet(
        &mut self,
        r: &Request,
        got: &Answer,
        declared: &mut BTreeSet<usize>,
        lost: &mut BTreeSet<usize>,
        book: &Book,
    ) {
        let m = &mut self.met;
        let halted = matches!(got, Answer::Failed(e) if shut_down(e) || storage(e));
        if halted {
            let Answer::Failed(e) = got else { return };
            m.shut += usize::from(shut_down(e));
            m.fatal += usize::from(storage(e));
            return;
        }
        if matches!(r, Request::Reused(..)) {
            m.reused += 1;
            return;
        }
        if matches!(r, Request::Alone(..)) {
            m.beside += usize::from(matches!(got, Answer::Ended { .. }));
            m.kept_out += usize::from(matches!(got, Answer::Failed(_)));
            return;
        }
        m.behind += usize::from(book.over());
        m.expired += usize::from(matches!(
            got,
            Answer::Failed(Error::Rejected {
                reason: RejectReason::TransactionExpired { .. }
            })
        ));
        if r.ends() {
            if book.over() {
                return;
            }
            let ended = matches!(got, Answer::Ended { .. });
            m.committed += usize::from(ended && matches!(r, Request::Commit(_)));
            m.rolled_back += usize::from(ended && matches!(r, Request::Rollback));
            return;
        }
        let items = match r {
            Request::Text(items, _) => items.as_slice(),
            _ => &[],
        };
        let declares: BTreeSet<usize> = (items.iter())
            .filter_map(|i| match i {
                Item::Declare(t) => Some(*t),
                _ => None,
            })
            .collect();
        let named = |of: &BTreeSet<usize>| {
            (items.iter()).any(|i| match i {
                Item::Fill(t, _) | Item::Read(t) | Item::Clear(t) => {
                    of.contains(t) && !declares.contains(t)
                }
                _ => false,
            })
        };
        match got {
            Answer::Ended { .. } => {
                m.relied += usize::from(named(declared));
                lost.retain(|t| !declares.contains(t));
                declared.extend(declares);
                return;
            }
            Answer::Unseen => m.unseen += 1,
            Answer::Failed(Error::Rejected { reason }) => match reason {
                RejectReason::Invalid { detail } => {
                    m.redeclared += usize::from(detail.contains("declared twice"));
                    m.orphaned += usize::from(named(lost));
                }
                RejectReason::MixedVersions => m.mixed += 1,
                RejectReason::KeyViolation { .. } => m.failed += 1,
                RejectReason::Cancelled => m.cancelled += 1,
                RejectReason::Terminated => m.terminated += 1,
                RejectReason::Denied { .. } => m.denied += 1,
                RejectReason::DeadlineExceeded => m.deadline += 1,
                RejectReason::StatementLimit { .. } => m.limited += 1,
                _ => {}
            },
            Answer::Failed(Error::Retry {
                reason: RetryReason::StreamIdle { .. },
            }) => m.idle += 1,
            Answer::Failed(Error::Retry { .. }) => m.conflicted += 1,
            Answer::Failed(_) | Answer::Refused(_) => {}
        }
        lost.extend(declares.difference(declared));
    }

    /// Run one transaction, halting the database under it when `halt`, and judge it unless the
    /// halt was fatal: then return it for the database opened again to be judged.
    fn transaction(&mut self, what: String, halt: Option<Halt>) -> Option<Book> {
        let before: BTreeMap<i64, i64> = (1..=STOOD).map(|k| (k, -k)).collect();
        let mut by = Conn::new(self.db(), CLERK);
        let limit = match self.aim {
            Some(Aim::Expires) => Some(self.rng.below(50_000) + 50_000),
            Some(_) => None,
            None => (self.rng.below(4) == 0).then(|| self.rng.below(8000) + 1),
        };
        if let Some(us) = limit {
            let limit = format!("Some {{ value: {us}us }}");
            results(
                self.db(),
                &format!("set setting TransactionLimit = {{ limit: {limit} }}"),
            );
        }
        let id = by.begin(&self.rt);
        if limit.is_some() {
            results(self.db(), "set setting TransactionLimit = { limit: None }");
        }
        let state = State::new(before.clone(), limit.map(Duration::from_micros));
        let audited = Vec::new();
        let mut book = Book {
            what,
            id,
            since: last_audited(self.db()),
            before,
            ways: vec![Way { state, audited }],
            asked: Vec::new(),
            halted: halt.is_some(),
            revoked: false,
        };
        let ends = match self.aim {
            Some(Aim::RollsBack) => false,
            Some(Aim::Commits) => true,
            _ => self.rng.below(2) == 0 || halt.is_some(),
        };
        let last = if halt == Some(Halt::Switch) || self.aim == Some(Aim::Halts) {
            1
        } else {
            BATCHES
        };
        let ends_in = ends.then_some(last);
        let halts_in = halt.map(|h| match h {
            _ if last == 1 => 1,
            Halt::Switch => last,
            Halt::Shutdown | Halt::Fatal => BATCHES - self.rng.below(2) * self.rng.below(BATCHES),
        });
        for row in 1..=BATCHES {
            let halt = halt.filter(|_| halts_in == Some(row));
            let past = self.batch(&by, &mut book, row as i64, ends_in == Some(row), halt);
            book.revoked = past.revoked;
            match past.halted {
                Some(Halt::Fatal) => return Some(book),
                Some(Halt::Shutdown) => {
                    self.db = Some(served(&self.rt));
                    if past.revoked {
                        grant(self.db());
                    }
                    break;
                }
                Some(Halt::Switch) => {
                    self.recorded(&book);
                    break;
                }
                None => {}
            }
            if past.revoked {
                grant(self.db());
            }
            if halts_in.is_some() {
                self.quiet(&book.what);
            }
            if past.terminated {
                let more: Vec<Way> = (book.ways.iter_mut())
                    .filter_map(|w| {
                        let state = w.state.terminate()?;
                        let audited = w.audited.clone();
                        Some(Way { state, audited })
                    })
                    .collect();
                book.ways.extend(more);
                by = Conn::new(self.db(), CLERK);
                self.settle(&by, &mut book);
            }
            if halts_in.is_none() && book.over() {
                break;
            }
        }
        if halt.is_none() && book.over() {
            self.settle(&by, &mut book);
        } else if halt.is_none() {
            let read = Request::Text(vec![Item::ReadAll], self.drawn());
            self.alone(&by, &mut book, read);
            let end = self.end();
            self.alone(&by, &mut book, end);
        }
        self.quiet(&book.what);
        self.met.resent += book.judge(&self.rt, self.db());
        self.met.judged += 1;
        self.clear();
        None
    }

    /// Send `r` with no other request of its transaction running, and take its answer.
    fn alone(&mut self, by: &Conn, book: &mut Book, r: Request) {
        let got = match by.send(&self.rt, book.id, &r, Stop::Never) {
            Err(e) => (Answer::Refused(e), None),
            Ok(task) => answered(&self.rt, &task),
        };
        let (none, lost) = (&mut BTreeSet::new(), &mut BTreeSet::new());
        self.meet(&r, &got.0, none, lost, book);
        book.take(r, Stop::Never, Past::default(), got);
    }

    /// Read through `by` once the requests sent before have let go of the transaction.
    fn settle(&mut self, by: &Conn, book: &mut Book) {
        let read = Request::Text(vec![Item::ReadAll], self.drawn());
        let busy = rejected(RejectReason::TransactionBusy);
        for _ in 0..10_000 {
            let got = match by.send(&self.rt, book.id, &read, Stop::Never) {
                Err(e) if e == busy => {
                    self.rt.yield_now();
                    continue;
                }
                Err(e) => (Answer::Refused(e), None),
                Ok(task) => answered(&self.rt, &task),
            };
            return book.take(read, Stop::Never, Past::default(), got);
        }
        panic!("{}: the requests sent hold their transaction", book.what);
    }

    /// Wait until each call of `book` has left a row of the audit, for at most a second: that of one
    /// stopped before it started follows its answer.
    fn recorded(&self, book: &Book) {
        let calls = book.asked.iter().filter(|a| !a.request.ends()).count();
        for _ in 0..100 {
            let rows = |f: &Found| f.calls.len() + f.denied;
            if book.found(self.db()).iter().map(rows).sum::<usize>() >= calls {
                return;
            }
            sleep(&self.rt, Duration::from_millis(10));
        }
    }

    /// Wait until every call of a role session has ended.
    fn quiet(&self, what: &str) {
        for _ in 0..10_000 {
            if query(self.db(), "from c in sys::calls select c.id").is_empty() {
                return;
            }
            self.rt.yield_now();
        }
        panic!("{what}: a call never ends");
    }

    /// Put back the rows that stood before the transactions.
    fn clear(&self) {
        results(
            self.db(),
            &format!("delete x in a where x.id > a.key({STOOD})"),
        );
        results(self.db(), "delete x in b");
        for k in 1..=STOOD {
            results(
                self.db(),
                &format!("update x in a where x.id == a.key({k}) set {{ x with v: -{k} }}"),
            );
        }
    }
}

/// Run a transaction of `seed` on `rt` for each of `halts`, which end the database under it, the
/// last alone by a fatal failure of the log. Returns that one, to be judged in the files it leaves.
fn transactions(
    rt: SimRuntime,
    seed: u64,
    halts: &[Option<Halt>],
    met: Met,
) -> (Option<Book>, Met) {
    let db = served(&rt);
    for k in 1..=STOOD {
        results(&db, &format!("insert a {{ id: a.key({k}), v: -{k} }}"));
    }
    let mut case = Case {
        rt,
        db: Some(db),
        rng: Rng::new(seed),
        next: REUSED as i64,
        met,
        files: Files::new(&format!("pipeline-{seed}")),
        version: 2,
        aim: None,
    };
    grant(case.db());
    let by = Conn::new(case.db(), CLERK);
    let first = Request::Alone(0, REUSED);
    let task = by.send(&case.rt, TxnId::NONE, &first, Stop::Never);
    let got = answer(&case.rt, &task.expect("it is sent"));
    let (rows, cut) = (Vec::new(), false);
    assert_eq!(Answer::Ended { rows, cut }, got, "seed {seed}");
    case.clear();
    for (txn, halt) in halts.iter().enumerate() {
        let what = format!("seed {seed}, transaction {txn}");
        case.aim = match halt {
            None => AIMS.get(txn).copied(),
            Some(Halt::Switch) => None,
            Some(_) => seed.is_multiple_of(2).then_some(Aim::Halts),
        };
        if let Some(book) = case.transaction(what, *halt) {
            return (Some(book), case.met);
        }
    }
    case.db().clone().close().expect("the database closes");
    (None, case.met)
}

/// Run [`transactions`] for each seed of `seeds`, and require what `floors` names of every `per`
/// seeds.
fn search(seeds: Range<u64>, per: usize, halts: &[Option<Halt>], floors: Floors) {
    let mut met = Met::default();
    let seeds = sweep(seeds);
    // Rare switches leave the writes sent just before a migration waiting as it is asked for.
    let switch_rate = if halts.contains(&Some(Halt::Switch)) {
        0.1
    } else {
        0.2
    };
    for seed in seeds.clone() {
        let config = || Config {
            switch_rate,
            ..Config::default()
        };
        let mut sim = Sim::new(seed, config());
        let (book, then) = run(&mut sim, |rt| transactions(rt, seed, halts, met));
        met = then;
        let Some(book) = book else { continue };
        let mut sim = Sim::with_files(seed, config(), sim.files());
        met.resent += run(&mut sim, |rt| {
            let db = served(&rt);
            if book.revoked {
                grant(&db);
            }
            let replayed = book.judge(&rt, &db);
            db.close().expect("the database closes");
            replayed
        });
        met.judged += 1;
    }
    let runs = (seeds.end - seeds.start) as usize;
    for (what, count, floor) in floors(&met) {
        assert_reached(what, count, (floor * runs / per).max(1));
    }
    assert_eq!(runs * halts.len(), met.judged, "{met:?}");
}

/// Returns each case a search is to reach, how often it did, and the floor.
type Floors = fn(&Met) -> Vec<(&'static str, usize, usize)>;

#[test]
fn requests_sent_at_once_are_answered_as_those_sent_one_after_another() {
    search(5200..5203, 3, &[None; TXNS], |met| {
        vec![
            ("texts relying on one sent before", met.relied, 12),
            ("texts orphaned by one that left nothing", met.orphaned, 6),
            ("temp relations declared again", met.redeclared, 3),
            ("requests at another version", met.mixed, 6),
            ("failed requests", met.failed, 6),
            ("cancelled requests", met.cancelled, 9),
            ("dropped requests", met.unseen, 9),
            ("requests of a terminated session", met.terminated, 9),
            ("requests of a role that lost its grants", met.denied, 3),
            ("requests past a deadline", met.deadline, 3),
            ("requests past a limit", met.limited, 3),
            ("requests past their transaction's limit", met.expired, 1),
            ("requests of an idle stream", met.idle, 3),
            ("requests a conflict ended", met.conflicted, 2),
            ("Commits answered with End", met.committed, 3),
            ("Rollbacks answered with End", met.rolled_back, 3),
            (
                "ends asked to stop before they were answered",
                met.unstopped,
                2,
            ),
            ("requests behind an end", met.behind, 3),
            ("requests answered from a record", met.resent, 3),
            ("Commits sent again while the first ran", met.joined, 1),
            ("texts under the number of another", met.reused, 3),
            ("writes beside a transaction", met.beside, 3),
            ("writes beside one that a stop kept out", met.kept_out, 2),
        ]
    });
}

/// Contract: as the search above, of transactions under which the database closes, and of one
/// under which every write of its log fails.
#[test]
fn requests_a_halt_of_the_database_meets_are_answered_as_it_leaves_them() {
    let mut halts = [Some(Halt::Shutdown); HALTS];
    halts[HALTS - 1] = Some(Halt::Fatal);
    search(5400..5416, 16, &halts, |met| {
        vec![
            ("requests a shutdown answered", met.shut, 4),
            ("requests a fatal failure answered", met.fatal, 4),
            (
                "requests stopped before a shutdown, answered so",
                met.beat[0],
                1,
            ),
            (
                "requests stopped before a shutdown, answered otherwise",
                met.outrun[0],
                1,
            ),
            (
                "requests stopped before a fatal failure, answered so",
                met.beat[1],
                1,
            ),
            (
                "requests stopped before a fatal failure, answered otherwise",
                met.outrun[1],
                1,
            ),
        ]
    });
}

/// Contract: as the searches above, of transactions beside which a migration switches the database.
/// Each write beside one that waits for the migration, whether that or its owner stops it, leaves
/// one row of the audit that states its answer.
#[test]
fn requests_a_migration_meets_are_answered_and_audited_as_it_leaves_them() {
    search(5444..5445, 1, &[Some(Halt::Switch); SWITCHES], |met| {
        let stopped = met.switched + met.withdrawn;
        vec![("calls stopped at the door of a migration", stopped, 2)]
    });
}

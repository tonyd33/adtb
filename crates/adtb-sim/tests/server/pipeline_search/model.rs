//! What the requests of one interactive transaction answer, leave on it and record, run one after
//! another. Each rule is the specification's, never read off the engine.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use adtb::{ConflictOn, Error, FatalReason, Limit, RejectReason, RetryReason, Value};

use super::{STOOD, rejected};

/// A temp relation, its row type, and a row of it with key `k` whose `v` holds `n`.
type Temp = (&'static str, &'static str, fn(i64) -> String);

pub(super) const TEMPS: [Temp; 4] = [
    ("t", "{ k: I64, v: I64 }", |n| {
        format!("{{ k: {n}, v: {n} }}")
    }),
    ("u", "{ k: I64, v: Text }", |n| {
        format!("{{ k: {n}, v: \"n{n}\" }}")
    }),
    ("w", "{ a: I64, k: I64, v: Text }", |n| {
        format!("{{ a: 0, k: {n}, v: \"n{n}\" }}")
    }),
    ("x", "{ k: I64 }", |n| format!("{{ k: {n} }}")),
];

/// Returns how the `v` of the row holding `n` of temp relation `t` prints, its `k` for `x`.
fn held(t: usize, n: i64) -> String {
    match t {
        1 | 2 => format!("{:?}", Value::Text(format!("n{n}").into())),
        _ => format!("{:?}", Value::Int(n)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Item {
    Declare(usize),
    Fill(usize, i64),
    Read(usize),
    Clear(usize),
    Insert(i64),
    /// Write the row another transaction may hold.
    Bump(i64, i64),
    ReadAll,
    /// Insert the key of the row no transaction writes.
    Fail,
}

impl Item {
    pub(super) fn text(self) -> String {
        match self {
            Item::Declare(t) => format!("temp relation {} : {} key k", TEMPS[t].0, TEMPS[t].1),
            Item::Fill(t, n) => format!("insert {} {}", TEMPS[t].0, (TEMPS[t].2)(n)),
            Item::Read(3) => "from r in x select r.k".to_owned(),
            Item::Read(t) => format!("from r in {} select r.v", TEMPS[t].0),
            Item::Clear(t) => format!("delete r in {}", TEMPS[t].0),
            Item::Insert(n) => format!("insert a {{ v: {n} }}"),
            Item::Bump(row, n) => {
                format!("update x in a where x.id == a.key({row}) set {{ x with v: {n} }}")
            }
            Item::ReadAll => "from x in a select x.v".to_owned(),
            Item::Fail => format!("insert a {{ id: a.key({STOOD}), v: 0 }}"),
        }
    }
}

/// A request of the transaction, or a write outside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Request {
    /// A text holding these items and a comment naming it apart from every other.
    Text(Vec<Item>, i64),
    /// A call reading the relation, its argument apart from every other call's.
    Registered(i64),
    Commit(Option<u64>),
    Rollback,
    /// A text of its own transaction inserting a row into `b`, under a request number.
    Alone(i64, u64),
    /// As `Alone`, under a number another call committed with.
    Reused(i64, u64),
}

impl Request {
    /// Returns the text of a request sent as one.
    pub(super) fn text(&self) -> Option<String> {
        match self {
            Request::Text(items, n) => {
                let lines: Vec<String> = items.iter().map(|i| i.text()).collect();
                Some(format!("{}\n-- {n}", lines.join("\n")))
            }
            Request::Alone(n, _) | Request::Reused(n, _) => Some(format!("insert b {{ v: {n} }}")),
            Request::Registered(_) | Request::Commit(_) | Request::Rollback => None,
        }
    }

    /// Returns whether it is a Commit or a Rollback, which no request of its owner stops.
    pub(super) fn ends(&self) -> bool {
        matches!(self, Request::Commit(_) | Request::Rollback)
    }
}

/// What stops a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Never,
    /// Its owner, once the engine has had this many turns.
    Cancel(u64),
    /// As `Cancel`, dropping the task, whose answer nobody then sees.
    Drop(u64),
    /// The end of its session, as `Cancel`.
    Terminate(u64),
    /// The loss of the grants its role calls by, as `Cancel`.
    Revoke(u64),
    /// Its stream left idle past [`IDLE`], as `Cancel`.
    Idle(u64),
    Deadline(Duration),
    Limit(Duration),
}

/// How long a stream that is stopped as idle is said to have been.
pub(super) const IDLE: Duration = Duration::from_millis(7);

/// What ends the database under a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Halt {
    Shutdown,
    /// Every write of its log fails.
    Fatal,
    /// A migration switches the database, which stays open.
    Switch,
}

/// What had happened to a request's session, role and database before its answer was taken.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Past {
    pub(super) terminated: bool,
    pub(super) revoked: bool,
    pub(super) halted: Option<Halt>,
    /// How the database halts while the batch of the request runs: a request nobody saw the answer
    /// of may then end by it.
    pub(super) halting: Option<Halt>,
}

impl Past {
    /// Returns whether a request stopped before it started may leave no row of the audit, as the
    /// database stops before it is written.
    fn unwritten(self) -> bool {
        matches!(self.halting, Some(Halt::Shutdown | Halt::Fatal))
    }

    /// Returns whether `e` is the answer of a request the end of the database stopped.
    fn shut(self, e: &Error) -> bool {
        let shut = matches!(self.halted, Some(Halt::Shutdown | Halt::Switch));
        (shut_down(e) && shut) || (storage(e) && self.halted == Some(Halt::Fatal))
    }
}

/// How a request was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// It ended with these rows, some of them never delivered when `cut`.
    Ended {
        rows: Vec<String>,
        cut: bool,
    },
    Failed(Error),
    /// The submit refused it.
    Refused(Error),
    /// Its task was dropped.
    Unseen,
}

impl Answer {
    /// Returns whether the end of its database, or a switch of it, stopped the request.
    pub(super) fn shut_down(&self) -> bool {
        matches!(self, Answer::Failed(e) if shut_down(e))
    }
}

/// The rows of the audit a request leaves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Audited {
    Nothing,
    /// One `Call` row holding this error, `None` for a call that succeeded.
    Call(Option<Error>),
    /// One `Denied` row and no `Call` row.
    Denied,
    /// None or a `Call` row holding this error: the database halted before the row was written.
    Unwritten(Error),
    /// None or one of any outcome: the database stopped as the call ran, and none learnt which.
    Unknown,
}

impl Audited {
    /// Returns whether `calls`, the outcome of each `Call` row found, and `denied`, the number of
    /// `Denied` rows, are what the request leaves.
    pub(super) fn holds(&self, calls: &[String], denied: usize) -> bool {
        let failed = |e: &Error| format!("Failed {{ error: {} }}", e.value());
        match self {
            Audited::Nothing => calls.is_empty() && denied == 0,
            Audited::Call(None) => *calls == ["Succeeded".to_owned()] && denied == 0,
            Audited::Call(Some(e)) => *calls == [failed(e)] && denied == 0,
            Audited::Denied => calls.is_empty() && denied == 1,
            Audited::Unwritten(e) => denied == 0 && (calls.is_empty() || *calls == [failed(e)]),
            Audited::Unknown => calls.len() + denied <= 1,
        }
    }
}

/// The version the transaction runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Text,
    Registered,
}

/// Whether a transaction runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Life {
    #[default]
    Open,
    /// It committed under this request number.
    Committed(Option<u64>),
    RolledBack,
    /// The engine aborted it for a conflict.
    Aborted,
    /// The engine aborted it at its transaction limit.
    Expired,
    /// A conflict its Commit of this number met ended it.
    Doomed(u64),
    /// The database stopped under it.
    Stopped,
}

/// What a transaction holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct State {
    at: Option<At>,
    pub(super) temps: BTreeMap<usize, BTreeSet<i64>>,
    /// The value of each row that stood before, and those inserted.
    pub(super) stood: BTreeMap<i64, i64>,
    inserted: BTreeSet<i64>,
    /// The rows that stood before it wrote.
    bumped: BTreeMap<i64, i64>,
    /// The row another transaction wrote and committed since this one began, and what a write of
    /// it fails with.
    pub(super) taken: Option<(i64, Error)>,
    /// The transaction limit it began under.
    limit: Option<Duration>,
    pub(super) life: Life,
}

impl State {
    /// Returns the state of a transaction under `limit` that ran nothing, `stood` the rows before it.
    pub(super) fn new(stood: BTreeMap<i64, i64>, limit: Option<Duration>) -> State {
        State {
            stood,
            limit,
            ..State::default()
        }
    }

    pub(super) fn values(&self) -> BTreeSet<i64> {
        self.stood.values().chain(&self.inserted).copied().collect()
    }

    /// Returns what a call past its transaction limit fails with.
    fn expired(&self) -> Error {
        rejected(RejectReason::TransactionExpired {
            limit: self.limit.expect("a transaction expires at its limit"),
            idle: false,
        })
    }

    /// Returns the state once it passed its transaction limit, `None` when it has none or has
    /// ended.
    fn expiring(&self) -> Option<State> {
        let runs = self.life == Life::Open && self.limit.is_some();
        runs.then(|| self.living(Life::Expired))
    }

    /// Returns whether it committed a row.
    pub(super) fn wrote(&self) -> bool {
        let wrote = !self.bumped.is_empty() || !self.inserted.is_empty();
        wrote && matches!(self.life, Life::Committed(_))
    }

    /// Returns the values that stand once it has ended, `base` those that stand without it.
    pub(super) fn left_in(&self, base: &BTreeMap<i64, i64>) -> BTreeSet<i64> {
        let mut rows = base.clone();
        if !matches!(self.life, Life::Committed(_)) {
            return rows.into_values().collect();
        }
        rows.extend(&self.bumped);
        rows.values().chain(&self.inserted).copied().collect()
    }

    /// Returns the state once a request that runs at `at` was admitted and left nothing else.
    fn fixed(&self, at: At) -> State {
        State {
            at: Some(at),
            ..self.clone()
        }
    }

    /// Returns the states in which a migration may switch the database: it waits while the
    /// transaction is open.
    fn switched(&self) -> Option<State> {
        match self.life {
            Life::Open => self.expiring(),
            _ => Some(self.clone()),
        }
    }

    /// End it, where it runs, with the session that began it. Returns the state in which it had
    /// passed its transaction limit before.
    pub(super) fn terminate(&mut self) -> Option<State> {
        let expired = self.expiring();
        if self.life == Life::Open {
            self.life = Life::Aborted;
        }
        expired
    }

    fn living(&self, life: Life) -> State {
        State {
            life,
            ..self.clone()
        }
    }

    /// Returns the state once the database stopped under a request: a transaction still open then
    /// never commits.
    fn halted(&self) -> State {
        match self.life {
            Life::Open => self.living(Life::Stopped),
            Life::Committed(_)
            | Life::RolledBack
            | Life::Aborted
            | Life::Expired
            | Life::Doomed(_)
            | Life::Stopped => self.clone(),
        }
    }

    /// Returns why the check refuses `items`, one line for each declaration and then each other
    /// item it refuses.
    fn refused(&self, items: &[Item]) -> Option<Error> {
        let mut known: BTreeSet<usize> = self.temps.keys().copied().collect();
        let mut why = Vec::new();
        for i in items {
            if let Item::Declare(t) = *i
                && !known.insert(t)
            {
                why.push(format!("temp relation `{}` is declared twice", TEMPS[t].0));
            }
        }
        for i in items {
            match *i {
                Item::Fill(t, _) if !known.contains(&t) => {
                    why.push(format!("no `{}` in scope", TEMPS[t].0));
                }
                Item::Read(t) | Item::Clear(t) if !known.contains(&t) => why.push(format!(
                    "`{}` is a parameter of this text, but the call supplies no value for it",
                    TEMPS[t].0
                )),
                _ => {}
            }
        }
        (!why.is_empty()).then(|| {
            rejected(RejectReason::Invalid {
                detail: why.join("\n"),
            })
        })
    }

    /// Returns the answer to `r`, a request of the transaction, sent alone, with the state it
    /// leaves.
    pub(super) fn after(&self, r: &Request) -> (Result<Vec<String>, Error>, State) {
        if let (Life::Committed(Some(n)), Request::Commit(Some(again))) = (self.life, r)
            && n == *again
        {
            return (Ok(Vec::new()), self.clone());
        }
        match (self.life, r) {
            (Life::Open, _) => {}
            (Life::Aborted | Life::Doomed(_) | Life::Expired, Request::Rollback) => {
                return (Ok(Vec::new()), self.living(Life::RolledBack));
            }
            (Life::Expired, _) => return (Err(self.expired()), self.clone()),
            _ => {
                let unknown = rejected(RejectReason::UnknownTransaction);
                return (Err(unknown), self.clone());
            }
        }
        let (at, items) = match r {
            Request::Text(items, _) => (At::Text, items.as_slice()),
            Request::Registered(_) => (At::Registered, [Item::ReadAll].as_slice()),
            Request::Commit(n) => return (Ok(Vec::new()), self.living(Life::Committed(*n))),
            Request::Rollback => return (Ok(Vec::new()), self.living(Life::RolledBack)),
            Request::Alone(..) | Request::Reused(..) => {
                unreachable!("a write of its own is no request of a transaction")
            }
        };
        if let Some(e) = self.refused(items) {
            return (Err(e), self.clone());
        }
        if self.at.is_some_and(|fixed| fixed != at) {
            return (Err(rejected(RejectReason::MixedVersions)), self.clone());
        }
        let mut next = self.fixed(at);
        let mut rows = Vec::new();
        for i in items {
            match *i {
                Item::Declare(t) => drop(next.temps.insert(t, BTreeSet::new())),
                Item::Fill(t, n) => assert!(next.temps.get_mut(&t).expect("checked").insert(n)),
                Item::Read(t) => rows.extend(next.temps[&t].iter().map(|n| held(t, *n))),
                Item::Clear(t) => next.temps.get_mut(&t).expect("checked").clear(),
                Item::Insert(n) => drop(next.inserted.insert(n)),
                Item::Bump(row, n) => {
                    if let Some((_, e)) = self.taken.as_ref().filter(|(taken, _)| *taken == row) {
                        return (Err(e.clone()), self.living(Life::Aborted));
                    }
                    next.stood.insert(row, n);
                    next.bumped.insert(row, n);
                }
                Item::ReadAll => {
                    rows.extend(
                        next.values()
                            .iter()
                            .map(|n| format!("{:?}", Value::Int(*n))),
                    );
                }
                Item::Fail => {
                    let key = RejectReason::KeyViolation {
                        relation: "app::a".to_owned(),
                        key: format!("a.key({STOOD})"),
                    };
                    return (Err(rejected(key)), self.fixed(at));
                }
            }
        }
        rows.sort();
        (Ok(rows), next)
    }
}

/// Returns whether `e` is the refusal of a request sent once the transaction had passed its limit
/// and before a Rollback sent earlier had ended it, or before the database stopped under one.
fn refused_before(from: &State, e: &Error) -> bool {
    let ended = matches!(from.life, Life::RolledBack | Life::Stopped);
    ended && from.limit.is_some() && from.expired() == *e
}

/// Returns whether `e` is a failure `stop` makes of a request, at any point of it.
pub(super) fn stopped_by(e: &Error, stop: Stop, past: Past) -> bool {
    let reason = match e {
        Error::Rejected { reason } => reason,
        Error::Retry {
            reason: RetryReason::StreamIdle { limit },
        } => return matches!(stop, Stop::Idle(_)) && *limit == IDLE,
        _ => return false,
    };
    match reason {
        RejectReason::Cancelled => matches!(stop, Stop::Cancel(_) | Stop::Drop(_)),
        RejectReason::Terminated => past.terminated,
        RejectReason::DeadlineExceeded => matches!(stop, Stop::Deadline(_)),
        RejectReason::StatementLimit { limit } => {
            matches!(stop, Stop::Limit(after) if *limit == (Limit::Time { after }))
        }
        _ => false,
    }
}

/// Returns whether `e` is the answer of a call its owner stopped, which one that has not started
/// gets before its row is written.
fn asked(e: &Error) -> bool {
    match e {
        Error::Rejected { reason } => {
            matches!(reason, RejectReason::Cancelled | RejectReason::Terminated)
        }
        Error::Retry { reason } => matches!(reason, RetryReason::StreamIdle { .. }),
        Error::Fatal { .. } => false,
    }
}

/// Returns whether `r`, a call that ended, may have kept back output: it has a result, and its owner
/// cancelled it or left its stream idle, its deadline passed, its session was terminated or the
/// database halted.
fn may_cut(r: &Request, stop: Stop, past: Past) -> bool {
    let has_result = match r {
        Request::Text(items, _) => {
            (items.iter()).any(|i| matches!(i, Item::Read(_) | Item::ReadAll))
        }
        _ => matches!(r, Request::Registered(_)),
    };
    let stopped = matches!(stop, Stop::Cancel(_) | Stop::Idle(_) | Stop::Deadline(_));
    has_result && (stopped || past.terminated || past.halted.is_some())
}

fn shutting() -> Error {
    Error::Retry {
        reason: RetryReason::Shutdown,
    }
}

pub(super) fn shut_down(e: &Error) -> bool {
    *e == shutting()
}

pub(super) fn storage(e: &Error) -> bool {
    matches!(
        e,
        Error::Fatal {
            reason: FatalReason::Storage { .. }
        }
    )
}

pub(super) fn denied(e: &Error) -> bool {
    matches!(
        e,
        Error::Rejected {
            reason: RejectReason::Denied { .. }
        }
    )
}

/// Returns each state `from` may be in once `r`, stopped by `stop` after `past`, was answered
/// `got`, with the rows of the audit it then left.
pub(super) fn left(
    from: &State,
    r: &Request,
    stop: Stop,
    past: Past,
    got: &Answer,
) -> Vec<(State, Audited)> {
    let (want, next) = from.after(r);
    if r.ends() {
        return (ended(from, r, past, got, (want, next)).into_iter())
            .map(|s| (s, Audited::Nothing))
            .collect();
    }
    let at = match r {
        Request::Text(..) => At::Text,
        _ => At::Registered,
    };
    let runs = !matches!(want, Err(ref e) if next == *from && !matches!(
        e,
        Error::Rejected { reason: RejectReason::KeyViolation { .. } }
    ));
    let failing = |states: Vec<State>, e: &Error| -> Vec<(State, Audited)> {
        (states.into_iter())
            .map(|s| (s, Audited::Call(Some(e.clone()))))
            .collect()
    };
    let either = || {
        let mut states = vec![from.clone()];
        states.extend(runs.then(|| from.fixed(at)));
        states
    };
    let lost = || vec![(from.halted(), Audited::Unknown)];
    let switched = || {
        let row = Audited::Call(Some(shutting()));
        from.switched().map(|s| (s, row))
    };
    let failed = |e: &Error| match e {
        e if denied(e) && past.revoked => vec![(from.clone(), Audited::Denied)],
        e if shut_down(e) && past.halted == Some(Halt::Shutdown) => {
            vec![(from.clone(), Audited::Nothing)]
        }
        e if shut_down(e) && past.halted == Some(Halt::Switch) => switched().into_iter().collect(),
        e if storage(e) && past.halted == Some(Halt::Fatal) => lost(),
        e if stopped_by(e, stop, past) => {
            let states = match e {
                _ if from.life == Life::Stopped => return lost(),
                Error::Rejected { reason } => match reason {
                    RejectReason::Cancelled => vec![from.clone()],
                    RejectReason::StatementLimit { .. } if !runs => Vec::new(),
                    RejectReason::StatementLimit { .. } => vec![from.fixed(at)],
                    _ => either(),
                },
                _ => either(),
            };
            let halts = past.unwritten() && asked(e);
            (states.into_iter())
                .map(|s| match halts {
                    true => (s, Audited::Unwritten(e.clone())),
                    false => (s, Audited::Call(Some(e.clone()))),
                })
                .collect()
        }
        _ => Vec::new(),
    };
    let expired = from.expiring().map(|s| {
        let e = s.expired();
        (s, Audited::Call(Some(e)))
    });
    match (got, want) {
        (Answer::Refused(e), _) if refused_before(from, e) => {
            vec![(from.clone(), Audited::Call(Some(e.clone())))]
        }
        (Answer::Unseen, want) => {
            let mut all = vec![(next, Audited::Call(want.err()))];
            all.extend(expired);
            let cancelled = rejected(RejectReason::Cancelled);
            all.push((
                from.clone(),
                match past.unwritten() {
                    true => Audited::Unwritten(cancelled),
                    false => Audited::Call(Some(cancelled)),
                },
            ));
            if past.terminated {
                all.extend(failing(either(), &rejected(RejectReason::Terminated)));
            }
            if past.revoked {
                all.push((from.clone(), Audited::Denied));
            }
            match past.halted {
                Some(Halt::Shutdown) => all.push((from.clone(), Audited::Nothing)),
                Some(Halt::Fatal) => all.extend(lost()),
                Some(Halt::Switch) => all.extend(switched()),
                None => {}
            }
            all
        }
        (Answer::Failed(e) | Answer::Refused(e), _) if matches!(&expired, Some((_, Audited::Call(Some(x)))) if x == e) => {
            expired.into_iter().collect()
        }
        (_, _) if from.life == Life::Stopped => match got {
            Answer::Failed(e) => failed(e),
            _ => Vec::new(),
        },
        (Answer::Ended { rows, cut: false }, Ok(want)) if *rows == want => {
            vec![(next, Audited::Call(None))]
        }
        (Answer::Ended { rows, cut: true }, Ok(want))
            if may_cut(r, stop, past) && rows.iter().all(|r| want.contains(r)) =>
        {
            vec![(next, Audited::Call(None))]
        }
        (Answer::Failed(e) | Answer::Refused(e), Err(want)) if *e == want => {
            vec![(next, Audited::Call(Some(want)))]
        }
        (Answer::Failed(e), _) => failed(e),
        _ => Vec::new(),
    }
}

/// Returns the state `from` is in once `r`, a numbered Commit, met a conflict: another transaction
/// committed a row that of `from` may have read before it, and a gate of request numbers read those
/// recorded before its own. The Commit sent again while it runs answers the same.
fn doomed(from: &State, r: &Request) -> Option<State> {
    let Request::Commit(Some(n)) = r else {
        return None;
    };
    let meets = from.life == Life::Doomed(*n) || (from.life == Life::Open && from.taken.is_some());
    meets.then(|| from.living(Life::Doomed(*n)))
}

fn over_requests(e: &Error) -> bool {
    matches!(
        e,
        Error::Retry {
            reason: RetryReason::Serialization {
                on: ConflictOn::Relation(on),
                ..
            }
        } if on == "catalog::requests.Request"
    )
}

/// Returns each state `from` may be in once `r`, a Commit or a Rollback whose answer sent alone is
/// `want`, leaving `next`, was answered `got`. Nothing stops one but the end of the database, and
/// one answered so may have run.
fn ended(
    from: &State,
    r: &Request,
    past: Past,
    got: &Answer,
    (want, next): (Result<Vec<String>, Error>, State),
) -> Vec<State> {
    // A close answers the outcome of a commit it meets, a failure of the log only itself.
    let halted = |by: Option<Halt>| match by {
        Some(Halt::Shutdown) => vec![from.clone()],
        Some(Halt::Switch) => from.switched().into_iter().collect(),
        Some(Halt::Fatal) => {
            let commits = matches!(r, Request::Commit(_)) && from.life == Life::Open;
            let mut states = vec![from.halted()];
            states.extend(commits.then(|| next.clone()));
            states
        }
        None => Vec::new(),
    };
    let commits = matches!(r, Request::Commit(_));
    let open = past.terminated && commits && from.life == Life::Open;
    let terminated = open.then(|| from.living(Life::Aborted));
    match got {
        Answer::Failed(Error::Rejected {
            reason: RejectReason::UnknownTransaction,
        }) if open => terminated.into_iter().collect(),
        Answer::Refused(e) if commits && refused_before(from, e) => vec![from.clone()],
        Answer::Failed(e) | Answer::Refused(e)
            if commits && from.expiring().is_some_and(|s| s.expired() == *e) =>
        {
            from.expiring().into_iter().collect()
        }
        Answer::Unseen if past.halting.is_some() => {
            let mut states = halted(past.halting);
            states.push(next);
            states.extend(terminated);
            states.extend(doomed(from, r));
            states.extend(from.expiring().filter(|_| commits));
            states
        }
        Answer::Unseen => {
            let mut states = vec![next];
            states.extend(terminated);
            states.extend(doomed(from, r));
            states.extend(from.expiring().filter(|_| commits));
            states
        }
        Answer::Failed(e) if past.shut(e) => halted(past.halted),
        _ if from.life == Life::Stopped => Vec::new(),
        Answer::Failed(e) if over_requests(e) => doomed(from, r).into_iter().collect(),
        Answer::Ended { rows, cut: false } if want.as_ref().is_ok_and(|w| w == rows) => vec![next],
        Answer::Failed(e) | Answer::Refused(e) if want.as_ref() == Err(e) => vec![next],
        _ => Vec::new(),
    }
}

/// Returns each way a write of its own transaction, stopped by `stop` after `past` and answered
/// `got`, may have ended: whether it committed and the rows of the audit it left.
pub(super) fn alone(stop: Stop, past: Past, got: &Answer) -> Vec<(bool, Audited)> {
    let failed = |e: Error| (false, Audited::Call(Some(e)));
    // A close answers the outcome of a commit it meets, a failure of the log only itself.
    let halted = || match past.halted {
        Some(Halt::Shutdown) => vec![(false, Audited::Nothing)],
        Some(Halt::Switch) => vec![failed(shutting())],
        Some(Halt::Fatal) => vec![(false, Audited::Unknown), (true, Audited::Call(None))],
        None => Vec::new(),
    };
    match got {
        Answer::Ended { rows, cut: false } if rows.is_empty() => {
            vec![(true, Audited::Call(None))]
        }
        Answer::Unseen => {
            let mut all = vec![
                (true, Audited::Call(None)),
                failed(rejected(RejectReason::Cancelled)),
            ];
            if past.unwritten() {
                all.push((false, Audited::Unknown));
            }
            if past.terminated {
                all.push(failed(rejected(RejectReason::Terminated)));
            }
            if past.revoked {
                all.push((false, Audited::Denied));
            }
            all.extend(halted());
            all
        }
        Answer::Failed(e) if denied(e) && past.revoked => vec![(false, Audited::Denied)],
        Answer::Failed(e) if past.shut(e) => halted(),
        Answer::Failed(e) if stopped_by(e, stop, past) => {
            if past.unwritten() && asked(e) {
                vec![(false, Audited::Unwritten(e.clone()))]
            } else {
                vec![failed(e.clone())]
            }
        }
        _ => Vec::new(),
    }
}

//! Contract: a call of an interactive transaction answered `Cancelled` leaves nothing on it, at
//! whatever step of the call the cancel arrives, in process and through a session: not the version
//! it ran at, the temp relation it declared, the file it read, the rows it wrote with the keys they
//! drew, or its time against the idle limit. A call that ended before the cancel leaves them all.

use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::{
    AdHocTransaction, CancelToken, Database, Error, InTxn, Log, OpenOptions, Pins, Registered,
    Registration, RejectReason, RetryReason, RoleBinding, Task, TaskOptions, TxnCallOptions, TxnId,
    TxnOptions, Value,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::results;
use adtb_simkit::open::{FILE, open, options};
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, every_case, sweep};
use adtb_testkit::scratch::Scratch;

use crate::server_files::finish;

const APP: &str = r"module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
add type Staged = { line: I64, v: I64 }
";

const CALLS: &str = "import app
query v () -> Set I64 = from x in a select x.v
";

/// What each search call declares, reads and writes first.
const STAGE: &str = r#"temp relation t : Staged key line
insert t from (from r in read_csv("f.csv", Staged) select r)
"#;

/// What an earlier call declares and writes, and what each search call after it writes there.
const EARLIER: &str = "temp relation u : Staged key line\ninsert u { line: 1, v: 30 }";
const MORE: &str = "insert u { line: 2, v: 40 }\n";

const STAGED: &str = "from r in t select r.v";
const ROWS: &str = "from x in a select x.v\n";
const KEPT: &str = "from r in u select r.v";
const IDLE: Duration = Duration::from_secs(60);

const SEEDS: Range<u64> = 1400..1403;

/// The turns the canceller gives the other threads between two points of one seed, as many as there
/// are seeds under the deep profile, where they meet every turn once. The seeds start evenly over
/// the points between.
const STRIDE: u64 = 31;

/// The points past a call's end after which its search stops.
const PAST: usize = 3;

/// The way the calls of a transaction are made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    InProcess,
    Session,
}

/// When a call is cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// Once other threads have had this many turns since it was made.
    Turns(u64),
    /// As the engine reaches this step of its work since it was made, from 0.
    Step(u64),
    /// While it waits on another transaction's write.
    Waiting,
    /// While it waits so, past the idle limit.
    Idle,
}

/// The call made after the cancelled one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Registered,
    /// Ad hoc text, as an earlier call of the transaction was.
    Text,
}

/// An interactive transaction by the way its calls are made.
enum Open<'a> {
    InProcess(
        Box<AdHocTransaction<'a, SimRuntime>>,
        Registered<SimRuntime>,
    ),
    Session(RoleBinding<SimRuntime>, TxnId),
}

type Answer = Result<Vec<String>, Error>;

/// The steps the engine takes until the call is to be cancelled, `None` once it is, and the token
/// it then cancels itself.
type Armed = Arc<Mutex<Option<(u64, Option<CancelToken>)>>>;

/// How many turns the engine gives other threads at the step a call is to be cancelled at.
const LINGER: usize = 24;

/// The most turns a call takes to reach the last of its steps.
const TURNS: usize = 4000;

struct World<'a> {
    rt: SimRuntime,
    db: &'a Database<SimRuntime>,
    files: &'a Scratch,
    armed: Armed,
}

impl World<'_> {
    fn begin(&self, path: Path) -> Open<'_> {
        let opts = TxnOptions::default();
        match path {
            Path::InProcess => Open::InProcess(
                Box::new(self.db.begin(&opts).expect("a transaction")),
                self.db.registered("calls").expect("it is registered"),
            ),
            Path::Session => {
                let authority = self.db.role_authority();
                let session = authority.session("owner").expect("a session");
                let binding = (authority.bind(&session, "calls", &Pins::default())).expect("binds");
                let begin = binding.begin(&opts).expect("a Begin is admitted");
                let id = loop {
                    if let Some(id) = super::registry::answered_begin(&begin) {
                        break id;
                    }
                    sleep(&self.rt, Duration::from_millis(1));
                };
                Open::Session(binding, id)
            }
        }
    }

    /// Write `f.csv` with one line holding `v`.
    fn file(&self, v: i64) {
        std::fs::write(self.files.join("f.csv"), format!("line,v\n1,{v}\n"))
            .expect("it is written");
        self.rt.take_in(self.files, &|_| true);
    }

    fn wait(&self, d: Duration) {
        sleep(&self.rt, d);
    }

    /// Wait until `when`, the transaction `holder` answering calls while it is past the idle limit.
    fn until(&self, when: When, holder: Option<&mut Open<'_>>) {
        match when {
            When::Turns(n) => (0..n).for_each(|_| self.rt.yield_now()),
            When::Step(_) => {
                let armed = || self.armed.lock().expect("unpoisoned").is_some();
                for _ in (0..TURNS).take_while(|_| armed()) {
                    self.rt.yield_now();
                }
            }
            When::Waiting => self.wait(Duration::from_millis(5)),
            When::Idle => {
                let holder = holder.expect("a call waits on another transaction");
                for _ in 0..3 {
                    self.wait(IDLE / 2);
                    holder.text(self, ROWS).expect("the holder reads");
                }
            }
        }
    }
}

impl Open<'_> {
    fn text(&mut self, w: &World<'_>, text: &str) -> Answer {
        match self {
            Open::InProcess(t, _) => in_process(t, text, &TxnCallOptions::default()),
            Open::Session(b, id) => {
                let task = b.submit_text_in(*id, text, &[], TaskOptions::default())?;
                finish(&w.rt, &task).map(sorted)
            }
        }
    }

    fn registered(&mut self, w: &World<'_>) -> Answer {
        match self {
            Open::InProcess(t, calls) => {
                let got = t.call(calls, 1, &[], &TxnCallOptions::default())?;
                let InTxn::Rows(rows) = got else {
                    panic!("a query returns rows")
                };
                Ok(shown(vec![rows.value]))
            }
            Open::Session(b, id) => {
                let task = b.submit_in(*id, 1, Vec::new(), TaskOptions::default())?;
                finish(&w.rt, &task).map(sorted)
            }
        }
    }

    /// Run `text` as a call cancelled at `when`. Returns its answer.
    fn cancelled(
        &mut self,
        w: &World<'_>,
        text: &str,
        when: When,
        holder: Option<&mut Open<'_>>,
    ) -> Answer {
        let token = CancelToken::new();
        if let When::Step(n) = when {
            let own = matches!(self, Open::InProcess(..)).then(|| token.clone());
            *w.armed.lock().expect("unpoisoned") = Some((n, own));
        }
        let got = match self {
            Open::Session(b, id) => {
                let opts = TaskOptions::default();
                let task: Task<SimRuntime> = b.submit_text_in(*id, text, &[], opts)?;
                task.supply(usize::MAX);
                w.until(when, holder);
                task.cancel();
                finish(&w.rt, &task).map(sorted)
            }
            Open::InProcess(t, _) => {
                let opts = TxnCallOptions {
                    cancel: Some(token.clone()),
                    ..TxnCallOptions::default()
                };
                let rt = w.rt.clone();
                let canceller = w.rt.spawn("canceller", move || {
                    match when {
                        When::Turns(n) => (0..n).for_each(|_| rt.yield_now()),
                        When::Step(_) => return,
                        When::Waiting | When::Idle => {
                            sleep(&rt, Duration::from_millis(5));
                        }
                    }
                    token.cancel();
                });
                let got = in_process(t, text, &opts);
                w.rt.join(canceller);
                got
            }
        };
        *w.armed.lock().expect("unpoisoned") = None;
        got
    }

    fn rollback(self, w: &World<'_>) {
        match self {
            Open::InProcess(t, _) => t.rollback().expect("it rolls back"),
            Open::Session(b, id) => {
                let task = b.rollback(id).expect("a Rollback is admitted");
                assert_eq!(Ok(Vec::new()), finish(&w.rt, &task));
            }
        }
    }
}

fn sorted(mut rows: Vec<String>) -> Vec<String> {
    rows.sort();
    rows
}

fn shown(items: Vec<adtb::DynRows>) -> Vec<String> {
    let rows = items.into_iter().flatten();
    sorted(rows.map(|v| format!("{:?}", v.expect("a row"))).collect())
}

fn in_process(
    t: &mut AdHocTransaction<'_, SimRuntime>,
    text: &str,
    opts: &TxnCallOptions,
) -> Answer {
    t.query_text(text, &[], opts).map(shown)
}

fn ints(vs: &[i64]) -> Vec<String> {
    sorted(vs.iter().map(|v| format!("{:?}", Value::Int(*v))).collect())
}

fn rejected(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

/// How often the search met each outcome, by the call made next.
#[derive(Clone, Copy, Debug, Default)]
struct Met {
    /// The calls cancelled by a turn, and by a step, before they ended.
    cancelled: [[usize; 2]; 2],
    /// The calls that ended before their cancel.
    ended: [usize; 2],
}

/// Make a call in a transaction by `path`, cancelled at `when`, then the call `next`, and assert
/// what the first left. Returns whether the first ended.
fn round(w: &World<'_>, path: Path, when: When, next: Next, what: &str) -> bool {
    w.file(7);
    let waits = matches!(when, When::Waiting | When::Idle);
    let write = "update x in a where x.id == a.key(1) set { x with v: 5 }";
    let mut holder = waits.then(|| {
        let mut holder = w.begin(Path::Session);
        holder.text(w, write).expect("the holder writes");
        holder
    });
    let mut t = w.begin(path);
    let more = match next {
        Next::Registered => "",
        Next::Text => {
            t.text(w, EARLIER).expect("the earlier call runs");
            MORE
        }
    };
    let text = format!("{STAGE}{more}insert a {{ v: 100 }}\n{write}\n{STAGED}");
    let got = t.cancelled(w, &text, when, holder.as_mut());
    w.wait(Duration::from_millis(1));
    w.file(8);
    let ended = match got {
        Ok(rows) => {
            let dropped = path == Path::Session && rows.is_empty();
            assert!(dropped || rows == ints(&[7]), "{what}: {rows:?}");
            true
        }
        Err(e) => {
            assert_eq!(rejected(RejectReason::Cancelled), e, "{what}");
            false
        }
    };
    assert!(!(waits && ended), "{what}: a call that waits does not end");
    match (next, ended) {
        (Next::Registered, false) => assert_eq!(Ok(ints(&[0])), t.registered(w), "{what}"),
        (Next::Registered, true) => {
            let mixed = Err(rejected(RejectReason::MixedVersions));
            assert_eq!(mixed, t.registered(w), "{what}");
        }
        (Next::Text, false) => {
            let text = format!("{STAGE}{STAGED}\n{ROWS}{KEPT}");
            assert_eq!(Ok(ints(&[8, 0, 30])), t.text(w, &text), "{what}");
        }
        (Next::Text, true) => {
            let text = format!("{STAGED}\n{ROWS}{KEPT}");
            assert_eq!(Ok(ints(&[7, 5, 100, 30, 40])), t.text(w, &text), "{what}");
            let read = r#"from r in read_csv("f.csv", Staged) select r.v"#;
            let Err(Error::Retry {
                reason: RetryReason::FileChanged { .. },
            }) = t.text(w, read)
            else {
                panic!("{what}: a file an ended call read is pinned")
            };
        }
    }
    t.rollback(w);
    if let Some(holder) = holder {
        holder.rollback(w);
    }
    ended
}

/// Run `body` over a database of one row of `a`, at 0, and an idle limit of [`IDLE`].
fn with_world<T>(seed: u64, name: &str, body: impl FnOnce(&World<'_>) -> T) -> T {
    let files = Scratch::new("cancel-search", &format!("{name}-{seed}"));
    let mut sim = Sim::new(
        seed,
        Config {
            switch_rate: 0.2,
            ..Config::default()
        },
    );
    run(&mut sim, |rt| {
        let opts = OpenOptions {
            registrations: vec![Registration::new("calls", CALLS)],
            file_root: Some(files.to_path_buf()),
            file_roots: vec![files.to_path_buf()],
            ..options(2)
        };
        let db = open(&rt, FILE, &Log::new([APP]), &opts).expect("the database opens");
        results(&db, "insert a { id: a.key(1), v: 0 }");
        results(
            &db,
            "set setting TransactionLimit = { limit: None }\n\
             set setting IdleLimit = { limit: Some { value: 60s } }",
        );
        let armed = Armed::default();
        let (steps, turns) = (armed.clone(), rt.clone());
        db.testing().on_step(move |_| {
            let mut armed = steps.lock().expect("unpoisoned");
            let token = match armed.as_mut() {
                None => return,
                Some((0, token)) => token.clone(),
                Some((left, _)) => {
                    *left -= 1;
                    return;
                }
            };
            *armed = None;
            drop(armed);
            match token {
                Some(token) => token.cancel(),
                None => (0..LINGER).for_each(|_| turns.yield_now()),
            }
        });
        let out = body(&World {
            rt,
            db: &db,
            files: &files,
            armed,
        });
        db.close().expect("the database closes");
        out
    })
}

fn search(path: Path) {
    let mut met = Met::default();
    let seeds = sweep(SEEDS);
    let runs = seeds.end - seeds.start;
    for seed in seeds.clone() {
        with_world(seed, &format!("{path:?}"), |w| {
            for next in [Next::Registered, Next::Text] {
                let n = next as usize;
                for (by, whens) in [When::Turns as fn(u64) -> When, When::Step]
                    .into_iter()
                    .enumerate()
                {
                    let stride = match by {
                        0 if every_case() => runs,
                        0 => STRIDE,
                        _ => 1,
                    };
                    let (mut past, mut at) = (0, (seed - seeds.start) * stride / runs);
                    while past < PAST {
                        let when = whens(at);
                        let what = format!("seed {seed}, {path:?}, {when:?}, then {next:?}");
                        if round(w, path, when, next, &what) {
                            met.ended[n] += 1;
                            past += 1;
                        } else {
                            met.cancelled[by][n] += 1;
                            past = 0;
                        }
                        at += stride;
                    }
                }
                let what = format!("seed {seed}, {path:?}, waiting, then {next:?}");
                round(w, path, When::Waiting, next, &what);
            }
        });
    }
    let runs = runs as usize;
    for n in 0..2 {
        assert_reached("calls cancelled by a turn", met.cancelled[0][n], runs);
        assert_reached("calls cancelled by a step", met.cancelled[1][n], 3 * runs);
        assert_reached("calls ended", met.ended[n], PAST * runs);
    }
}

#[test]
fn a_call_of_a_session_cancelled_at_any_step_leaves_nothing_on_its_transaction() {
    search(Path::Session);
}

#[test]
fn a_call_in_process_cancelled_at_any_step_leaves_nothing_on_its_transaction() {
    search(Path::InProcess);
}

/// The time a call waited until its cancel counts nothing against the idle limit.
#[test]
fn a_call_cancelled_after_waiting_past_the_idle_limit_leaves_its_transaction_open() {
    for seed in sweep(SEEDS) {
        with_world(seed, "idle", |w| {
            for next in [Next::Registered, Next::Text] {
                let what = format!("seed {seed}, idle, then {next:?}");
                round(w, Path::Session, When::Idle, next, &what);
            }
        });
    }
}

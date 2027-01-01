//! Contract: a call made within work that holds another database, a migration, a compaction's switch
//! or a metrics callback, on the thread that runs it, ends within 8 seconds whatever it waits for in
//! the database it calls, and is refused naming that work, though what it waits for waits for that
//! work in turn. A close refused so has stopped nothing.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::batch::{self, Batch, BatchBuilder, Type};
use adtb::key::{Scalar, Value as Stored};
use adtb::runtime::{Clock, ThreadId, Threads};
use adtb::testing::Knobs;
use adtb::{
    CallOptions, Database, Determinism, Error, HostFns, LoadOptions, Log, MetricsCallback,
    OpenOptions, Registration, RejectReason, TaskOptions, TxnOptions,
};
use adtb_sim::SimRuntime;
use adtb_simkit::api::query;
use adtb_simkit::open::{open, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::once;
use adtb_testkit::profile::{assert_reached, sweep};

use crate::switch_holders::{SOON, answered, beside};
use crate::switch_waits::{
    Answered, COMPACT, Files, STAYS, begun, call, ms, owner, rejected, unlimited, within,
};

const SCHEMA: &str = "module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
add type Unique = { id: Key u, n: I64 }
add relation u : Unique key id generate sequence
add unique (n) in u
add type Note = { id: Key notes, body: Text }
add relation notes : Note key id generate sequence
define fn slow (t: Text) -> Text = host \"slow\" version \"1.0\" deterministic
add index (slow(body)) in notes
";
const CALLS: &str = "import app\nquery total () -> I64 = count(x for x in a)\n";
const COUNT: &str = "count(x for x in a)";
const FILES: [&str; 2] = ["a.adt", "b.adt"];

/// The interval of a callback that is to run once an engine opens, before a poll finds the engine.
const AT_ONCE: Duration = Duration::from_micros(200);

type Code = Box<dyn FnOnce() + Send>;

/// What the next run of each database's host function runs, or of its metrics callback.
#[derive(Clone, Default)]
struct Slots(Arc<[Mutex<Option<Code>>; 2]>);

impl Slots {
    fn arm(&self, n: usize, code: Code) {
        let left = self.0[n].lock().unwrap().replace(code);
        assert!(left.is_none(), "the code armed before it ran");
    }

    fn run(&self, n: usize) {
        let code = self.0[n].lock().unwrap().take();
        if let Some(code) = code {
            code();
        }
    }
}

/// The work on the first database that makes the inner call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Outer {
    Migration,
    Compaction,
    Callback,
}

const OUTERS: [Outer; 3] = [Outer::Migration, Outer::Compaction, Outer::Callback];

/// How the second database loses a handle within a migration of the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Goes {
    Closes,
    /// Its last handle drops as a compaction of it runs, which switches it meanwhile.
    DropsBesideASwitch,
    /// Its callback closes it too and returns at once, and another handle stays.
    ClosesBesideAClose,
}

const GOES: [Goes; 3] = [
    Goes::DropsBesideASwitch,
    Goes::Closes,
    Goes::ClosesBesideAClose,
];

/// What holds the second database, and calls the first as it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Holder {
    /// A call that wrote a key, whose function calls.
    Call,
    /// An interactive transaction that wrote a key.
    Transaction,
    /// A command that holds the vacuum lock as its function calls.
    Setting,
    /// The job of an offline rebuild, whose function calls.
    Job,
    Callback,
    /// A migration, whose function calls.
    Switch,
}

const HOLDERS: [Holder; 6] = [
    Holder::Call,
    Holder::Transaction,
    Holder::Setting,
    Holder::Job,
    Holder::Callback,
    Holder::Switch,
];

/// A call on the second database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Inner {
    Read,
    Registered,
    /// Insert the key the holder wrote.
    Key,
    Note,
    Begin,
    Deferrable,
    Load,
    Verify,
    Vacuum,
    Setting,
    Reindex,
    Compact,
    Backup,
    Role,
    Apply,
    Close,
}

const INNERS: [Inner; 16] = [
    Inner::Read,
    Inner::Registered,
    Inner::Key,
    Inner::Note,
    Inner::Begin,
    Inner::Deferrable,
    Inner::Load,
    Inner::Verify,
    Inner::Vacuum,
    Inner::Setting,
    Inner::Reindex,
    Inner::Compact,
    Inner::Backup,
    Inner::Role,
    Inner::Apply,
    Inner::Close,
];

/// How a call ends beside a holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ends {
    /// It waits for this, as its refusal names it.
    Waits(&'static str),
    /// It is refused for what stayed open or ran on, as one within no other work is.
    Stayed,
    Succeeds,
    /// Not drawn: it closes the database, starts a job beside the holder, is refused at once, or copies
    /// the whole database.
    Other,
}

const VACUUM: &str = "the vacuum lock";
const SAFE: &str = "a safe snapshot";

fn ends(inner: Inner, holder: Holder) -> Ends {
    use Holder as H;
    use Inner as I;
    match (inner, holder) {
        (I::Close, H::Call | H::Setting | H::Switch) => Ends::Waits("running calls to return"),
        (I::Close, H::Job) => Ends::Waits("a job to end"),
        (I::Close | I::Apply, H::Callback) => Ends::Waits("a metrics callback to return"),
        (I::Apply, H::Call | H::Transaction | H::Setting) => Ends::Stayed,
        (I::Close | I::Apply, _) => Ends::Other,
        (_, H::Switch) => Ends::Waits("a switch to end"),
        (I::Key, H::Call | H::Transaction) => Ends::Waits("another transaction to end"),
        (I::Deferrable | I::Verify, H::Call | H::Transaction) => Ends::Waits(SAFE),
        (I::Verify | I::Vacuum | I::Setting, H::Setting | H::Job) => Ends::Waits(VACUUM),
        (I::Note, H::Job) => Ends::Waits("a rebuild that holds writes"),
        (I::Reindex | I::Compact | I::Backup, _) | (I::Deferrable, H::Setting | H::Job) => {
            Ends::Other
        }
        _ => Ends::Succeeds,
    }
}

fn until(rt: &SimRuntime, what: &str, d: Duration, mut done: impl FnMut() -> bool) {
    let latest = rt.now() + d;
    while !done() {
        assert!(rt.now() < latest, "{what} within {d:?}");
        sleep(rt, ms(20));
    }
}

/// How each call made within the outer work ended and how long it took.
type Made = Arc<Mutex<Vec<(Inner, Result<(), Error>, Duration)>>>;

type Call = Box<dyn FnOnce() -> Result<(), Error> + Send>;

/// Two databases, the function and the metrics callback of each running what is armed.
struct World {
    rt: SimRuntime,
    dbs: [Database<SimRuntime>; 2],
    files: [Files; 2],
    code: Slots,
    reports: Slots,
    next: AtomicUsize,
}

fn serving(n: usize, code: &Slots, reports: &Slots, every: Duration) -> OpenOptions {
    let mut fns = HostFns::new();
    let (code, reports) = (code.clone(), reports.clone());
    let slow = move |b: &Batch| -> Result<Batch, adtb::HostError> {
        code.run(n);
        let mut out = BatchBuilder::new(batch::Schema::new(vec![Type::Scalar(Scalar::Text)]));
        for i in 0..b.len() {
            let Stored::Text(t) = b.value(0, i) else {
                panic!("a text argument");
            };
            out.push_row(&[Stored::Text(t)]).expect("a row fits");
        }
        Ok(out.finish())
    };
    fns.register("slow", "1.0", Determinism::Deterministic, slow);
    OpenOptions {
        host_fns: fns,
        on_metrics: Some(MetricsCallback::new(every, move |_| reports.run(n))),
        registrations: vec![Registration::new("calls", CALLS)],
        testing: Knobs::without_background_vacuum(),
        ..options(3)
    }
}

/// Returns the detail of the refusal `got`, of the call `what`.
fn refused(got: Result<(), Error>, what: &str) -> String {
    match got {
        Err(Error::Rejected {
            reason: RejectReason::Invalid { detail },
        }) => detail,
        other => panic!("{what}: {other:?} is no refusal"),
    }
}

/// Returns the text of a migration that runs the function over the notes.
fn constraint(n: usize) -> String {
    format!(
        "module app\nadd constraint made{n} =\n  from x in notes\n  \
         where slow(x.body) == \"never\"\n  select x\n"
    )
}

impl World {
    fn new(rt: &SimRuntime, seed: u64) -> World {
        let (code, reports) = (Slots::default(), Slots::default());
        let dbs = [0, 1].map(|n| {
            let options = serving(n, &code, &reports, ms(100));
            let db = opened(rt, FILES[n], &Log::new([SCHEMA]), &options);
            unlimited(&db);
            call(&db, "insert notes { body: \"y\" }").expect("a note");
            db
        });
        World {
            rt: rt.clone(),
            dbs,
            files: [0, 1].map(|n| Files::new(&format!("pairs-{n}-{seed}"))),
            code,
            reports,
            next: AtomicUsize::new(1),
        }
    }

    /// Returns the text that applies `text`, given its number, as the next migration of database `n`.
    fn applies(&self, n: usize, text: Option<fn(usize) -> String>) -> String {
        let count = query(&self.dbs[n], "count(m for m in catalog::migrations)");
        let at = count[0].parse::<usize>().expect("a count") + 1;
        let text = match text {
            Some(text) => self.files[n].with(at, &text(at)),
            None => self.files[n].nth(at),
        };
        self.files[n].sent(&self.rt);
        text
    }

    /// Hold the second database as `holder` does, on a thread of its own, running `then` as it does.
    fn hold(&self, holder: Holder, key: usize, then: Code) -> Option<(ThreadId, Answered)> {
        let b = self.dbs[1].clone();
        let text = match holder {
            Holder::Callback => {
                self.reports.arm(1, then);
                return None;
            }
            Holder::Transaction => {
                return Some(beside(&self.rt, move || {
                    let mut t = b.begin(&TxnOptions::default())?;
                    within(&mut t, &format!("insert u {{ n: {key} }}"))?;
                    then();
                    t.commit(None).map(drop)
                }));
            }
            Holder::Call => {
                format!("insert u {{ n: {key} }}\ninsert notes {{ body: slow(\"z\") }}")
            }
            Holder::Setting => {
                let length = "if slow(\"a\") == \"a\" then 1h else 2h";
                format!("set setting RetentionWindow = {{ length: {length} }}")
            }
            Holder::Job => "reindex notes offline".to_owned(),
            Holder::Switch => self.applies(1, Some(constraint)),
        };
        self.code.arm(1, then);
        Some(beside(&self.rt, move || call(&b, &text)))
    }

    /// Returns the call `inner` on the second database, beside `holder` when one holds it.
    fn inner(&self, inner: Inner, holder: Option<Holder>, key: usize) -> Call {
        let b = self.dbs[1].clone();
        let begins = |opts: TxnOptions| {
            let b = b.clone();
            move || b.begin(&opts)?.commit(None).map(drop)
        };
        let text = match inner {
            Inner::Read => COUNT.to_owned(),
            Inner::Registered => {
                return Box::new(move || {
                    let calls = b.registered("calls")?;
                    let at = calls.ordinal("total").expect("the query is registered");
                    calls.call(at, &[], &CallOptions::default()).map(drop)
                });
            }
            Inner::Key => format!("insert u {{ n: {key} }}"),
            Inner::Note => "insert notes { body: \"n\" }".to_owned(),
            Inner::Begin => return Box::new(begins(TxnOptions::default())),
            Inner::Deferrable => {
                return Box::new(begins(TxnOptions {
                    read_only: true,
                    deferrable: true,
                    ..TxnOptions::default()
                }));
            }
            Inner::Load => {
                return Box::new(move || b.load(&LoadOptions::default())?.commit().map(drop));
            }
            Inner::Verify => "verify".to_owned(),
            Inner::Vacuum => "vacuum notes".to_owned(),
            Inner::Setting => "set setting RetentionWindow = { length: 2h }".to_owned(),
            Inner::Reindex => "reindex notes online".to_owned(),
            Inner::Compact => COMPACT.to_owned(),
            Inner::Backup => format!("backup to \"backup-{key}\""),
            Inner::Role => {
                return Box::new(move || b.role_authority().create_role(&format!("r{key}")));
            }
            Inner::Apply => self.applies(1, None),
            Inner::Close if holder.is_none_or(|h| h == Holder::Switch) => {
                return Box::new(move || b.close());
            }
            Inner::Close => {
                return Box::new(move || {
                    let mut idle = b.begin(&TxnOptions::default())?;
                    let got = b.clone().close();
                    within(&mut idle, "insert a { v: 2 }").expect("an open transaction");
                    idle.commit(None).expect("it commits");
                    got
                });
            }
        };
        Box::new(move || call(&b, &text))
    }

    /// Run `code` within `outer` of the first database.
    fn within(&self, outer: Outer, apply: &str, code: Code) -> Option<(ThreadId, Answered)> {
        let a = self.dbs[0].clone();
        let text = match outer {
            Outer::Callback => {
                self.reports.arm(0, code);
                return None;
            }
            Outer::Migration => apply.to_owned(),
            Outer::Compaction => {
                call(&a, COMPACT).expect("the job starts");
                let mut t = a.begin(&TxnOptions::default()).expect("a transaction");
                let waits = "count(j for j in sys::jobs where j.phase == \"waiting for calls\")";
                until(&self.rt, "the compaction waits", ms(5000), || {
                    let got = t.query_text(waits, &[], &Default::default());
                    let got = got
                        .expect("the jobs")
                        .pop()
                        .and_then(|mut rows| rows.next());
                    got.expect("a count").expect("a count") == adtb::Value::Int(1)
                });
                // The row is left for the last copy, which runs the function for its key.
                let row = "where value(key n) == 1";
                let body = self.next.fetch_add(1, Ordering::SeqCst);
                let update = format!("update n in notes {row} set {{ n with body: \"w{body}\" }}");
                within(&mut t, &update).expect("a write");
                self.code.arm(0, code);
                t.commit(None).expect("it commits");
                return None;
            }
        };
        self.code.arm(0, code);
        Some(beside(&self.rt, move || call(&a, &text)))
    }

    /// Wait until no job runs on either database.
    fn settle(&self) {
        for db in &self.dbs {
            until(&self.rt, "the jobs end", STAYS + SOON, || {
                query(db, "from j in sys::jobs select j.id").is_empty()
            });
        }
    }

    /// Make each call in turn within `outer` beside `holder`, which calls the first database from
    /// `after` the first of them on until the last has ended, and check how each ends.
    fn case(&self, outer: Outer, holder: Holder, after: Duration) -> Vec<Inner> {
        let what = format!("within {outer:?} beside {holder:?}, called after {after:?}");
        let key = self.next.fetch_add(1, Ordering::SeqCst);
        let [held, began, go, over]: [Arc<AtomicBool>; 4] = Default::default();
        // A callback holds nothing a read waits for, but a migration of its database.
        let back = match outer {
            Outer::Callback => self.applies(0, None),
            _ => "insert a { v: 1 }".to_owned(),
        };
        let apply = self.applies(0, Some(constraint));
        let drawn = INNERS.iter().filter(|&&i| ends(i, holder) != Ends::Other);
        let calls: Vec<_> = drawn
            .map(|&i| (i, self.inner(i, Some(holder), key)))
            .collect();
        let answers = Answered::default();
        let then: Code = {
            let (rt, a) = (self.rt.clone(), self.dbs[0].clone());
            let (held, go, over) = (held.clone(), go.clone(), over.clone());
            let answers = answers.clone();
            Box::new(move || {
                held.store(true, Ordering::SeqCst);
                until(&rt, "the calls begin", 2 * STAYS, || {
                    go.load(Ordering::SeqCst)
                });
                let mut got = call(&a, &back);
                while got.is_err() && !over.load(Ordering::SeqCst) {
                    got = call(&a, &back);
                }
                *answers.lock().unwrap() = Some((got, rt.now()));
            })
        };
        let holds = self.hold(holder, key, then);
        until(&self.rt, &format!("the hold {what}"), ms(2000), || {
            held.load(Ordering::SeqCst)
        });
        let made = Made::default();
        let code: Code = {
            let (rt, made) = (self.rt.clone(), made.clone());
            let (began, over) = (began.clone(), over.clone());
            Box::new(move || {
                began.store(true, Ordering::SeqCst);
                for (inner, call) in calls {
                    let at = rt.now();
                    let got = call();
                    let took = rt.now().saturating_since(at);
                    made.lock().unwrap().push((inner, got, took));
                }
                over.store(true, Ordering::SeqCst);
            })
        };
        let runs = self.within(outer, &apply, code);
        until(&self.rt, &format!("the calls {what}"), ms(2000), || {
            began.load(Ordering::SeqCst)
        });
        sleep(&self.rt, after);
        go.store(true, Ordering::SeqCst);
        let mut ended = 0;
        while !over.load(Ordering::SeqCst) {
            let before = ended;
            until(
                &self.rt,
                &format!("call {before} {what}"),
                STAYS + SOON,
                || {
                    ended = made.lock().unwrap().len();
                    ended > before || over.load(Ordering::SeqCst)
                },
            );
        }
        let made = std::mem::take(&mut *made.lock().unwrap());
        let ran = made.iter().map(|(inner, ..)| *inner).collect();
        for (inner, got, took) in made {
            let what = format!("{inner:?} {what}");
            self.check(outer, ends(inner, holder), got, took, &what);
        }
        let got = answered(&self.rt, &answers, STAYS + SOON, &what);
        if !matches!(holder, Holder::Callback | Holder::Switch) {
            assert_eq!(Ok(()), got, "the holder's call {what}");
        }
        for (thread, ended) in holds.into_iter().chain(runs) {
            assert_eq!(Ok(()), answered(&self.rt, &ended, SOON, &what), "{what}");
            self.rt.join(thread);
        }
        self.settle();
        ran
    }

    fn check(&self, outer: Outer, ends: Ends, got: Result<(), Error>, took: Duration, what: &str) {
        let by = match outer {
            Outer::Migration => "apply migrations under way, which holds another database alone",
            Outer::Compaction => "compact under way, which holds another database alone",
            Outer::Callback => {
                "metrics callback under way, which a close of another database waits for"
            }
        };
        match ends {
            Ends::Succeeds => {
                assert_eq!(Ok(()), got, "{what}");
                assert!(took < SOON, "{what}: {took:?}");
                return;
            }
            Ends::Waits(waits) => assert_eq!(
                format!(
                    "this call runs within the {by}, and has waited 8 seconds in the database it \
                     calls for {waits}"
                ),
                refused(got, what),
                "{what}"
            ),
            Ends::Stayed => {
                let got = refused(got, what);
                let suffix = format!("; `apply migrations` applied nothing, within the {by}");
                assert!(got.ends_with(&suffix), "{what}: {got}");
            }
            Ends::Other => panic!("{what} is drawn"),
        }
        // What it did before it had to wait is no part of the bound.
        assert!((STAYS..STAYS + SOON).contains(&took), "{what}: {took:?}");
    }

    /// Close the second database within `outer` beside a transaction and a result a session leaves
    /// open. Then open it again for each way it loses a handle within another such work.
    fn closes(self, outer: Outer) {
        let (rt, b) = (&self.rt, &self.dbs[1]);
        let by = owner(b);
        begun(rt, &by).expect("a transaction");
        let unread = by.submit_text(COUNT, &[], TaskOptions::default());
        let unread = unread.expect("it is admitted");
        let (made, runs) = self.timed(outer, self.inner(Inner::Close, None, 0));
        until(rt, "the close", SOON, || !made.lock().unwrap().is_empty());
        let got = made.lock().unwrap().pop().map(|(_, got, _)| got);
        assert_eq!(Some(Ok(())), got);
        runs.into_iter().for_each(|t| rt.join(t));
        assert_eq!(Err(rejected(RejectReason::Closed)), call(b, COUNT));
        drop((unread, by));

        // The callback of the engine a switch opens is to run before the drop next looks.
        let options = serving(1, &self.code, &self.reports, AT_ONCE);
        let mut last = opened(rt, FILES[1], &Log::new([SCHEMA]), &options);
        for goes in GOES {
            let (mut tries, mut waited) = (0, false);
            while !waited && tries < 4 {
                (last, waited) = self.loses_its_handle(last, goes);
                tries += 1;
            }
            assert_reached(&format!("a wait, {goes:?}"), usize::from(waited), 1);
        }
        for db in [last, self.dbs[0].clone()] {
            db.close().expect("the database closes");
        }
    }

    /// Lose `last`, a handle of the second database, within a migration of the first, which its
    /// callback, that of the engine that serves it by then, calls until it is let in: that ends within
    /// the bound, and the database closes once the callback has returned. Returns the database opened
    /// again, and whether the callback ran, before which a drop beside a switch may find the new
    /// engine.
    fn loses_its_handle(
        &self,
        last: Database<SimRuntime>,
        goes: Goes,
    ) -> (Database<SimRuntime>, bool) {
        let (rt, what) = (&self.rt, format!("the handle, {goes:?}"));
        let switches = goes == Goes::DropsBesideASwitch;
        let other = (goes == Goes::ClosesBesideAClose).then(|| last.clone());
        let [held, asked, go, returned]: [Arc<AtomicBool>; 4] = Default::default();
        let calls: Code = {
            let (on, a, own) = (rt.clone(), self.dbs[0].clone(), other.clone());
            let (held, go, returned) = (held.clone(), go.clone(), returned.clone());
            Box::new(move || {
                held.store(true, Ordering::SeqCst);
                until(&on, "the handle goes", STAYS, || go.load(Ordering::SeqCst));
                if let Some(own) = own {
                    assert_eq!(Ok(()), own.close(), "beside another close");
                }
                while call(&a, "insert a { v: 3 }").is_err() {}
                returned.store(true, Ordering::SeqCst);
            })
        };
        if switches {
            let (on, runs, goes) = (rt.clone(), held.clone(), go.clone());
            let reports = self.reports.clone();
            let copies = move || {
                runs.store(true, Ordering::SeqCst);
                until(&on, "the drop begins", STAYS, || {
                    goes.load(Ordering::SeqCst)
                });
                // The drop holds off the callback of this engine, so the next one's runs it.
                reports.arm(1, calls);
            };
            self.code.arm(1, Box::new(copies));
            call(&last, COMPACT).expect("the job starts");
        } else {
            self.reports.arm(1, calls);
        }
        until(rt, &what, ms(1000), || held.load(Ordering::SeqCst));
        let (made, runs) = self.timed(
            Outer::Migration,
            Box::new({
                let asked = asked.clone();
                move || {
                    asked.store(true, Ordering::SeqCst);
                    match goes {
                        Goes::Closes | Goes::ClosesBesideAClose => last.close(),
                        Goes::DropsBesideASwitch => {
                            drop(last);
                            Ok(())
                        }
                    }
                }
            }),
        );
        until(rt, &what, ms(2000), || asked.load(Ordering::SeqCst));
        sleep(rt, ms(20));
        go.store(true, Ordering::SeqCst);
        until(rt, &what, STAYS + SOON, || !made.lock().unwrap().is_empty());
        let (_, got, took) = made.lock().unwrap().pop().expect("it returned");
        if matches!(goes, Goes::Closes | Goes::ClosesBesideAClose) {
            let waits = ends(Inner::Close, Holder::Callback);
            self.check(Outer::Migration, waits, got, took, &what);
        }
        let ran = self.reports.0[1].lock().unwrap().take().is_none();
        assert!(ran || switches, "{what}: the callback runs");
        if ran {
            assert!((STAYS..STAYS + SOON).contains(&took), "{what}: {took:?}");
        }
        runs.into_iter().for_each(|t| rt.join(t));
        if let Some(other) = &other {
            until(rt, &what, SOON, || {
                call(other, COUNT) == Err(rejected(RejectReason::Closed))
            });
        }
        let every = if ran { ms(100) } else { AT_ONCE };
        let options = serving(1, &self.code, &self.reports, every);
        let mut again = None;
        until(rt, &format!("{what}: the file opens"), SOON, || {
            again = open(rt, FILES[1], &Log::new([SCHEMA]), &options).ok();
            again.is_some()
        });
        assert_eq!(ran, returned.load(Ordering::SeqCst), "{what}: the callback");
        (again.expect("it opened"), ran)
    }

    /// Run `call`, which closes the second database, within `outer` of the first. Returns where its
    /// outcome goes, and the thread of the outer work.
    fn timed(&self, outer: Outer, call: Call) -> (Made, Option<ThreadId>) {
        let made = Made::default();
        let (rt, ended) = (self.rt.clone(), made.clone());
        let apply = self.applies(0, Some(constraint));
        let code = move || {
            let at = rt.now();
            let got = call();
            let took = rt.now().saturating_since(at);
            ended.lock().unwrap().push((Inner::Close, got, took));
        };
        let runs = self.within(outer, &apply, Box::new(code));
        (made, runs.map(|(thread, _)| thread))
    }
}

#[test]
fn a_call_within_work_that_holds_another_database_ends_whatever_it_waits_for() {
    let mut reached: BTreeMap<(Inner, Holder), usize> = BTreeMap::new();
    let mut waited: BTreeMap<Outer, usize> = BTreeMap::new();
    for seed in sweep(0..1) {
        let ran = once(6400 + seed, move |rt| {
            let mut rng = Rng::new(seed);
            let world = World::new(&rt, seed);
            let mut ran = Vec::new();
            for (n, holder) in HOLDERS.into_iter().enumerate() {
                // A compaction costs most, so each world has one.
                let outer = match (n + seed as usize) % HOLDERS.len() {
                    0 => Outer::Compaction,
                    k => [Outer::Migration, Outer::Callback][(k + seed as usize / 6) % 2],
                };
                let inners = world.case(outer, holder, ms(rng.below(300)));
                ran.extend(inners.into_iter().map(|inner| (outer, inner, holder)));
            }
            world.closes(OUTERS[seed as usize % OUTERS.len()]);
            ran
        });
        for (outer, inner, holder) in ran {
            *reached.entry((inner, holder)).or_default() += 1;
            if ends(inner, holder) != Ends::Succeeds {
                *waited.entry(outer).or_default() += 1;
            }
        }
    }
    for (inner, holder) in INNERS.iter().flat_map(|&i| HOLDERS.map(|h| (i, h))) {
        if matches!(ends(inner, holder), Ends::Waits(_) | Ends::Stayed) {
            let count = reached.get(&(inner, holder)).copied().unwrap_or(0);
            assert_reached(&format!("{inner:?} beside {holder:?}"), count, 1);
        }
    }
    for outer in OUTERS {
        let count = waited.get(&outer).copied().unwrap_or(0);
        assert_reached(&format!("a call that waits within {outer:?}"), count, 5);
    }
}

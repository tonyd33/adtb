//! Contract: a right taken away while a text waits before its first effect stops the text with one
//! row of the audit and no effect; a text that keeps its rights runs, and so does one that waits
//! after its first effect was asked for. A bundle gone while a call of it waits for memory stops the
//! call.
//!
//! The waits held: a busy worker, a full memory budget, the writer of the deployed bundles, a safe
//! snapshot, the turn in a transaction, a vacuum the text asked for, and a row another transaction
//! wrote, which ends with a conflict and a rerun or without one. Each right is taken in the wait.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::runtime::{ThreadId, Threads};
use adtb::testing::Step;
use adtb::{
    CallOptions, Database, Error, Log, OpenOptions, QueryMemory, RejectReason, Task, TaskOptions,
    TxnCallOptions, TxnId, TxnOptions,
};
use adtb_sim::SimRuntime;
use adtb_simkit::api::query;
use adtb_simkit::open;
use adtb_testkit::common::sleep;
use adtb_testkit::process::once;
use adtb_testkit::profile::assert_reached;

use crate::registry::answered_begin;
use crate::server_binding::{Gate, bundle, finish, gated};

const NOTES: &str = "module shop
add module shop
add type Note = { id: Key notes, n: I64 }
add relation notes : Note key id generate sequence
define fn gate (n: I64) -> I64 = host \"gate\" version \"1.0\" deterministic
";
const GRANTS: &str =
    "module shop\ngrant insert notes, read notes, update notes to web\ngrant call fn gate to web\n";
const LOG: &[&str] = &[NOTES, GRANTS];

/// A text that holds its worker until the gate is lifted.
const GATE: &str = "from n in [1, 2] select gate(n)";

const CALLS: &str = "import shop
txn add () -> Key notes =
  transact
    let n = insert notes { n: 1 }
    return key n
query held () -> Set I64 = from n in [1, 2, 3] select n
";

/// The grant of a call of no bundle.
const GRANT: u64 = 16384;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Behind {
    Worker,
    Memory,
    Bundles,
    Safe,
    Turn,
    /// The vacuum it asked for.
    Vacuum,
    /// A row whose writer commits, so that the call conflicts and runs again.
    Conflict,
    /// A row whose writer aborts.
    Row,
}

impl Behind {
    /// Returns whether the call has asked for an effect before this wait, and none is undone by it.
    fn begun(self) -> bool {
        matches!(self, Behind::Vacuum | Behind::Row)
    }
}

/// A right, and how a text that lacks it is refused.
type Right = (&'static str, &'static str);

const ADHOC: Right = ("adhoc", "role `web` lacks `adhoc`");
const READ: Right = ("read catalog::settings", "role `web` may not run this text");
const MAINTAIN: Right = ("maintain", "role `web` lacks `maintain`");
const SCHEMA: Right = ("schema", "role `web` lacks `schema`");

/// A text, the waits it is held behind, the rights it needs and how many rows [`LEFT`] finds of it.
type Case = (&'static str, &'static [Behind], &'static [Right], usize);

const CASES: [Case; 7] = [
    (
        "count(s for s in catalog::settings)",
        &[Behind::Worker, Behind::Memory],
        &[ADHOC, READ],
        0,
    ),
    (
        "transact read_only deferrable\n  return count(s for s in catalog::settings)",
        &[Behind::Safe],
        &[ADHOC, READ],
        0,
    ),
    (
        "insert notes { n: 1 }",
        &[Behind::Memory, Behind::Turn],
        &[ADHOC],
        1,
    ),
    (
        "verify",
        &[Behind::Memory, Behind::Safe],
        &[ADHOC, MAINTAIN],
        0,
    ),
    (
        "update x in notes set { x with n: 1 }",
        &[Behind::Conflict, Behind::Row],
        &[ADHOC],
        1,
    ),
    (
        "vacuum notes",
        &[Behind::Memory, Behind::Vacuum],
        &[ADHOC, MAINTAIN],
        0,
    ),
    (
        "create role made",
        &[Behind::Memory, Behind::Bundles],
        &[ADHOC, SCHEMA],
        1,
    ),
];

/// The rows the texts leave.
const LEFT: [&str; 2] = [
    "from n in notes where n.n == 1 select n.n",
    "from r in catalog::roles where r.name == \"made\" select r.name",
];

struct World {
    db: Database<SimRuntime>,
    rt: SimRuntime,
    gate: Arc<Gate>,
}

impl World {
    /// Open a database whose query memory one text takes whole, or, with the bundles, one
    /// where one call takes its bundle's share and leaves a text its grant.
    fn new(rt: &SimRuntime, bundles: bool, workers: usize) -> World {
        let budget = if bundles { 2 * GRANT } else { GRANT };
        let gate = Arc::new(Gate::default());
        let options = || OpenOptions {
            query_memory: (QueryMemory::default())
                .with_budget(Some(budget))
                .with_per_query(Some(GRANT)),
            workers: Some(workers),
            ..gated(rt, &gate)
        };
        let at = |log: &[&str]| {
            let log = Log::new(log.iter().copied());
            open::open(rt, "waits.adt", &log, &options()).expect("the database opens")
        };
        let db = at(&LOG[..1]);
        for role in ["web", "gone"] {
            db.role_authority().create_role(role).expect("the role");
        }
        db.close().expect("it closes");
        let db = at(LOG);
        let authority = db.role_authority();
        let owner = authority.session("owner").expect("a session");
        for name in ["web-1.0", "web-1.1"].into_iter().filter(|_| bundles) {
            let body = format!("budget {{ memory: 0.1 }}\n{CALLS}");
            let bundle = bundle(name, LOG, &body);
            authority.register(&owner, &bundle).expect("it registers");
        }
        for (right, _) in [ADHOC, READ, MAINTAIN, SCHEMA] {
            let text = format!("grant {right} to web");
            authority.grant(&owner, &text).expect("it grants");
        }
        World {
            db,
            rt: rt.clone(),
            gate,
        }
    }

    /// Hold the worker until the gate is lifted, or else the memory until the output is taken.
    fn hold(&self, worker: bool) -> Task<SimRuntime> {
        let owner = self
            .db
            .role_authority()
            .session("owner")
            .expect("a session");
        let text = match worker {
            true => GATE,
            false => "from n in [1, 2, 3] select n",
        };
        let hold = owner.submit_text(text, &[], TaskOptions::default());
        let hold = hold.expect("the holding call is admitted");
        match worker {
            true => self.gate.wait(&self.rt),
            false => self.reached("the grant held", |(granted, _)| granted > 0),
        }
        hold
    }

    /// Wait until a call waits for what `behind` names.
    fn waiting(&self, behind: Behind) {
        let on = match behind {
            Behind::Bundles => "the lock of the deployed bundles' writers",
            Behind::Safe => "SafeSnapshot",
            Behind::Vacuum => "the vacuum it asked for",
            _ => "a concurrent writer of shop::notes.Note",
        };
        for _ in 0..1000 {
            let states = query(&self.db, "from c in sys::calls select c.state");
            if states.iter().any(|s| s.contains(on)) {
                return;
            }
            sleep(&self.rt, Duration::from_millis(1));
        }
        panic!("no call waits for {on}");
    }

    /// Hold the writer of the deployed bundles on a thread of its own until `go` is set.
    fn hold_bundles(&self, go: &Arc<AtomicBool>) -> ThreadId {
        let held = Arc::new(AtomicBool::new(false));
        let (rt, lifted, at) = (self.rt.clone(), go.clone(), held.clone());
        self.db.testing().on_step(move |s| {
            if s == Step::Logged && !at.swap(true, Ordering::SeqCst) {
                while !lifted.load(Ordering::SeqCst) {
                    sleep(&rt, Duration::from_millis(1));
                }
            }
        });
        let db = self.db.clone();
        let holder = self.rt.spawn("the holder", move || {
            db.role_authority().drop_role("gone").expect("it drops");
        });
        while !held.load(Ordering::SeqCst) {
            sleep(&self.rt, Duration::from_millis(1));
        }
        holder
    }

    /// Wait until the bytes granted and the calls waiting for memory satisfy `is`.
    fn reached(&self, what: &str, is: impl Fn((usize, usize)) -> bool) {
        for _ in 0..1000 {
            if is(self.db.testing().granted_and_waiting()) {
                return;
            }
            sleep(&self.rt, Duration::from_millis(1));
        }
        panic!("{what} never came");
    }
}

/// Returns the id of the transaction `begin` begins.
fn begun(rt: &SimRuntime, begin: &Task<SimRuntime>) -> TxnId {
    loop {
        if let Some(id) = answered_begin(begin) {
            return id;
        }
        rt.yield_now();
    }
}

/// What a text left: its refusal, its rows, and the rows of refusals in the audit.
type Left = (Option<Error>, usize, usize);

/// Take `right` from the role while its `text` waits behind `behind`. Returns what the text left.
fn waited(rt: &SimRuntime, text: &str, behind: Behind, right: Option<Right>) -> Left {
    let workers = if behind == Behind::Turn { 2 } else { 1 };
    let w = World::new(rt, false, workers);
    let authority = w.db.role_authority();
    let web = authority.session("web").expect("a session");
    let options = TaskOptions::default;
    let txn = (behind == Behind::Turn)
        .then(|| begun(rt, &web.begin(&TxnOptions::default()).expect("it begins")));
    let wrote = |text: &str| {
        let ran = w.db.query_text(text, &[], &CallOptions::default());
        drop(ran.expect("it writes"));
    };
    match behind {
        Behind::Vacuum => {
            for _ in 0..5 {
                wrote(&["insert notes { n: 7 }"; 10].join("\n"));
                wrote("delete x in notes where true");
            }
            wrote("set setting VacuumBudget = { io: 0.0001, cpu: 1.0 }");
        }
        Behind::Conflict | Behind::Row => wrote("insert notes { n: 0 }"),
        _ => {}
    }
    let writer = matches!(behind, Behind::Safe | Behind::Conflict | Behind::Row).then(|| {
        let mut t = w.db.begin(&TxnOptions::default()).expect("a transaction");
        let text = match behind {
            Behind::Safe => "insert notes { n: 2 }",
            _ => "update x in notes set { x with n: 2 }",
        };
        (t.query_text(text, &[], &TxnCallOptions::default())).expect("it writes");
        t
    });
    let go = Arc::new(AtomicBool::new(false));
    let bundles = (behind == Behind::Bundles).then(|| w.hold_bundles(&go));
    let hold = match (txn, behind) {
        (Some(t), _) => {
            let before = web.submit_text_in(t, GATE, &[], options());
            w.gate.wait(rt);
            Some(before.expect("the call before it is admitted"))
        }
        (None, Behind::Worker | Behind::Memory) => Some(w.hold(behind == Behind::Worker)),
        _ => None,
    };
    let task = match txn {
        None => web.submit_text(text, &[], options()),
        Some(t) => web.submit_text_in(t, text, &[], options()),
    };
    let task = task.expect("the waiting text is admitted");
    match behind {
        Behind::Worker | Behind::Turn => {}
        Behind::Memory => w.reached("the wait for memory", |(_, waiting)| waiting > 0),
        _ => w.waiting(behind),
    }
    let busy = bundles.map(|holder| {
        // The one worker is busy while the writer is free, so the revoke has it before the text.
        let busy = w.hold(true);
        go.store(true, Ordering::SeqCst);
        rt.join(holder);
        busy
    });
    if let Some((right, _)) = right {
        let owner = authority.session("owner").expect("a session");
        let text = format!("revoke {right} from web");
        authority.revoke(&owner, &text).expect("it revokes");
    }
    if behind == Behind::Vacuum {
        w.waiting(behind);
    }
    w.gate.lift();
    for hold in hold.into_iter().chain(busy) {
        finish(rt, &hold).expect("the holding call ends");
    }
    match writer {
        Some(t) if behind == Behind::Row => t.rollback().expect("it rolls back"),
        Some(t) => drop(t.commit(None).expect("it commits")),
        None => {}
    }
    let refused = finish(rt, &task).err();
    if let Some(t) = txn {
        let commit = web.commit(t, None, None).expect("it is sent");
        finish(rt, &commit).expect("a refused call leaves its transaction open");
    }
    let count = |text: &str| query(&w.db, text).len();
    let denied = count("from a in catalog::audit.Denied select a.seq");
    (refused, LEFT.map(count).iter().sum(), denied)
}

#[test]
fn a_right_taken_away_while_a_text_waits_stops_it_before_its_first_effect_alone() {
    let (mut seed, mut stopped, mut ran_on) = (5400, 0, 0);
    for (text, waits, rights, left) in CASES {
        for &behind in waits {
            for right in [None].into_iter().chain(rights.iter().copied().map(Some)) {
                seed += 1;
                let got = once(seed, |rt| waited(&rt, text, behind, right));
                let refused =
                    right
                        .filter(|_| !behind.begun())
                        .map(|(_, detail)| Error::Rejected {
                            reason: RejectReason::Denied {
                                detail: detail.to_owned(),
                            },
                        });
                let stops = usize::from(refused.is_some());
                stopped += stops;
                ran_on += usize::from(right.is_some()) - stops;
                let want = (refused, left * (1 - stops), stops);
                assert_eq!(want, got, "{text} behind {behind:?}, {right:?}");
            }
        }
    }
    assert_reached("texts stopped after their wait", stopped, 19);
    assert_reached("texts that had begun", ran_on, 3);
}

/// Contract: a bundle retired or superseded, or its call grant taken, while its calls wait for memory
/// stops them: one the program makes, which no grant concerns, a role's, and a role's in a
/// transaction.
#[test]
fn a_bundle_or_a_grant_gone_while_its_calls_wait_for_memory_stops_them() {
    let bundle = || "web-1.0".to_owned();
    let denied = RejectReason::Denied {
        detail: "role `web` may not make this call".to_owned(),
    };
    for (seed, change, reason, program) in [
        (
            5700,
            "retire bundle web-1.0",
            RejectReason::Retired { bundle: bundle() },
            true,
        ),
        (
            5701,
            "supersede bundle web-1.0 by web-1.1",
            RejectReason::BundleSuperseded { bundle: bundle() },
            true,
        ),
        (5702, "revoke call web-1.0 from web", denied, false),
    ] {
        once(seed, |rt| {
            let w = World::new(&rt, true, 1);
            let authority = w.db.role_authority();
            let bind = |role: &str| {
                let session = authority.session(role).expect("a session");
                let bound = authority.bind(&session, "web-1.0", &adtb::Pins::default());
                bound.expect("it binds")
            };
            let options = TaskOptions::default;
            let owner = authority.session("owner").expect("a session");
            let granted = authority.grant(&owner, "grant call web-1.0 to web");
            granted.expect("it grants");
            let web = bind("web");
            let txn = begun(&rt, &web.begin(&TxnOptions::default()).expect("it begins"));
            let held = bind("owner").submit(2, Vec::new(), options());
            let hold = held.expect("the holding call is admitted");
            w.reached("the grant held", |(granted, _)| granted > 0);
            let served = [
                web.submit(1, Vec::new(), options()),
                web.submit_in(txn, 1, Vec::new(), options()),
            ];
            let called = w.db.registered("web-1.0").expect("it is served");
            let got = Arc::new(Mutex::new(None));
            let answer = got.clone();
            let caller = rt.spawn("caller", move || {
                let called = called.call(1, &[], &CallOptions::default());
                *answer.lock().expect("no panic held it") = called.err();
            });
            w.reached("the waits for memory", |(_, waiting)| waiting == 3);
            match program {
                true => drop(query(&w.db, change)),
                false => authority.revoke(&owner, change).expect("it revokes"),
            }
            finish(&rt, &hold).expect("the holding call ends");
            let want = Some(Error::Rejected { reason });
            for task in served {
                let task = task.expect("the waiting call is admitted");
                assert_eq!(want, finish(&rt, &task).err(), "{change}");
            }
            rt.join(caller);
            let program = want.filter(|_| program);
            assert_eq!(program, got.lock().expect("no panic held it").take());
        });
    }
}

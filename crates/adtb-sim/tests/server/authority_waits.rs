//! Contract: a right taken away, or a bundle retired or superseded, while a call waits to run stops
//! the call before it has any effect, whatever it waits for; a call that keeps its rights runs.
//! Each kind of call is held behind a busy worker and behind a full memory budget, and each change
//! is made during the wait.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::{
    CallOptions, Database, Error, Log, OpenOptions, QueryMemory, RejectReason, Task, TaskOptions,
    TxnId, TxnOptions,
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
const GRANTS: &str = "module shop\ngrant insert notes to web\n";
const LOG: &[&str] = &[NOTES, GRANTS];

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
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Work {
    Read,
    Write,
    Deferrable,
    InTxn,
    Verify,
    Call,
    CallInTxn,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    Nothing,
    Adhoc,
    Read,
    Maintain,
    CallGrant,
    Retire,
    Supersede,
}

const WORKS: [Work; 7] = [
    Work::Read,
    Work::Write,
    Work::Deferrable,
    Work::InTxn,
    Work::Verify,
    Work::Call,
    Work::CallInTxn,
];

const CHANGES: [Change; 7] = [
    Change::Nothing,
    Change::Adhoc,
    Change::Read,
    Change::Maintain,
    Change::CallGrant,
    Change::Retire,
    Change::Supersede,
];

impl Work {
    fn of_bundle(self) -> bool {
        matches!(self, Work::Call | Work::CallInTxn)
    }

    fn writes(self) -> bool {
        matches!(
            self,
            Work::Write | Work::InTxn | Work::Call | Work::CallInTxn
        )
    }

    fn text(self) -> &'static str {
        match self {
            Work::Read => "count(s for s in catalog::settings)",
            Work::Deferrable => {
                "transact read_only deferrable\n  return count(s for s in catalog::settings)"
            }
            Work::Write | Work::InTxn => "insert notes { n: 1 }",
            Work::Verify => "verify",
            Work::Call | Work::CallInTxn => unreachable!("a bundle's call has no text"),
        }
    }

    /// Returns what the wait ends with when `change` was made in it.
    fn refused(self, change: Change) -> Option<RejectReason> {
        let denied = |detail: &str| {
            Some(RejectReason::Denied {
                detail: detail.to_owned(),
            })
        };
        let bundle = "web-1.0".to_owned();
        match (self.of_bundle(), change) {
            (false, Change::Adhoc) => denied("role `web` lacks `adhoc`"),
            (false, Change::Read) if matches!(self, Work::Read | Work::Deferrable) => {
                denied("role `web` may not run this text")
            }
            (false, Change::Maintain) if self == Work::Verify => {
                denied("role `web` lacks `maintain`")
            }
            (true, Change::CallGrant) => denied("role `web` may not make this call"),
            (true, Change::Retire) => Some(RejectReason::Retired { bundle }),
            (true, Change::Supersede) => Some(RejectReason::BundleSuperseded { bundle }),
            _ => None,
        }
    }
}

struct World {
    db: Database<SimRuntime>,
    rt: SimRuntime,
    gate: Arc<Gate>,
}

impl World {
    /// Open a database whose query memory one text takes whole, or, for the calls `of_bundle`, one
    /// where one call takes its bundle's share and leaves a text its grant.
    fn new(rt: &SimRuntime, of_bundle: bool) -> World {
        let budget = if of_bundle { 2 * GRANT } else { GRANT };
        let gate = Arc::new(Gate::default());
        let options = || OpenOptions {
            query_memory: (QueryMemory::default())
                .with_budget(Some(budget))
                .with_per_query(Some(GRANT)),
            ..gated(rt, &gate)
        };
        let at = |log: &[&str]| {
            let log = Log::new(log.iter().copied());
            open::open(rt, "waits.adt", &log, &options()).expect("the database opens")
        };
        let db = at(&LOG[..1]);
        db.role_authority().create_role("web").expect("the role");
        db.close().expect("it closes");
        let db = at(LOG);
        let authority = db.role_authority();
        let owner = authority.session("owner").expect("a session");
        for name in ["web-1.0", "web-1.1"] {
            let body = format!("budget {{ memory: 0.1 }}\n{CALLS}");
            let bundle = bundle(name, LOG, &body);
            authority.register(&owner, &bundle).expect("it registers");
        }
        for right in [
            "adhoc",
            "maintain",
            "read catalog::settings",
            "call web-1.0",
        ] {
            let text = format!("grant {right} to web");
            authority.grant(&owner, &text).expect("it grants");
        }
        World {
            db,
            rt: rt.clone(),
            gate,
        }
    }

    /// Hold what `work` waits for until [`World::release`].
    fn hold(&self, work: Work, behind: Behind) -> Task<SimRuntime> {
        let authority = self.db.role_authority();
        let owner = authority.session("owner").expect("a session");
        let hold = match (behind, work.of_bundle()) {
            (Behind::Memory, true) => {
                let b = authority.bind(&owner, "web-1.0", &adtb::Pins::default());
                (b.expect("it binds")).submit(2, Vec::new(), TaskOptions::default())
            }
            (Behind::Memory, false) => {
                owner.submit_text("from n in [1, 2, 3] select n", &[], TaskOptions::default())
            }
            (Behind::Worker, _) => owner.submit_text(
                "from n in [1, 2] select gate(n)",
                &[],
                TaskOptions::default(),
            ),
        };
        let hold = hold.expect("the holding call is admitted");
        match behind {
            Behind::Worker => self.gate.wait(&self.rt),
            Behind::Memory => self.reached("the grant held", |(granted, _)| granted > 0),
        }
        hold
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

    fn change(&self, change: Change) {
        let authority = self.db.role_authority();
        let owner = authority.session("owner").expect("a session");
        let revoke = |right: &str| {
            let text = format!("revoke {right} from web");
            authority.revoke(&owner, &text).expect("it revokes");
        };
        match change {
            Change::Nothing => {}
            Change::Adhoc => revoke("adhoc"),
            Change::Read => revoke("read catalog::settings"),
            Change::Maintain => revoke("maintain"),
            Change::CallGrant => revoke("call web-1.0"),
            Change::Retire => drop(query(&self.db, "retire bundle web-1.0")),
            Change::Supersede => drop(query(&self.db, "supersede bundle web-1.0 by web-1.1")),
        }
    }
}

/// Make `change` while a call of `work` waits behind `behind`. Returns its refusal and the rows
/// its work left.
fn waited(rt: &SimRuntime, work: Work, behind: Behind, change: Change) -> (Option<Error>, usize) {
    let w = World::new(rt, work.of_bundle());
    let authority = w.db.role_authority();
    let web = authority.session("web").expect("a session");
    let binding = (authority.bind(&web, "web-1.0", &adtb::Pins::default())).expect("it binds");
    let begun = |task: Task<SimRuntime>| -> TxnId {
        loop {
            if let Some(id) = answered_begin(&task) {
                return id;
            }
            rt.yield_now();
        }
    };
    let options = TaskOptions::default;
    let txn = match work {
        Work::InTxn => Some(begun(web.begin(&TxnOptions::default()).expect("it begins"))),
        Work::CallInTxn => Some(begun(
            binding.begin(&TxnOptions::default()).expect("it begins"),
        )),
        _ => None,
    };
    let hold = w.hold(work, behind);
    let task = match (txn, work.of_bundle()) {
        (None, false) => web.submit_text(work.text(), &[], options()),
        (Some(t), false) => web.submit_text_in(t, work.text(), &[], options()),
        (None, true) => binding.submit(1, Vec::new(), options()),
        (Some(t), true) => binding.submit_in(t, 1, Vec::new(), options()),
    };
    let task = task.expect("the waiting call is admitted");
    if behind == Behind::Memory {
        w.reached("the wait for memory", |(_, waiting)| waiting > 0);
    }
    w.change(change);
    w.gate.lift();
    finish(rt, &hold).expect("the holding call ends");
    let refused = finish(rt, &task).err();
    if let Some(t) = txn {
        let commit = match work.of_bundle() {
            true => binding.commit(t, None, None),
            false => web.commit(t, None, None),
        };
        finish(rt, &commit.expect("it is sent"))
            .expect("a refused call leaves its transaction open");
    }
    (refused, query(&w.db, "from n in notes select n.n").len())
}

#[test]
fn a_right_taken_away_while_a_call_waits_stops_it_whatever_it_waits_for() {
    let (mut stopped, mut ran) = (0, 0);
    let mut seed = 5400;
    for work in WORKS {
        for behind in [Behind::Worker, Behind::Memory] {
            for change in CHANGES {
                if !work.of_bundle() && matches!(change, Change::Retire | Change::Supersede) {
                    continue;
                }
                seed += 1;
                let (got, rows) = once(seed, |rt| waited(&rt, work, behind, change));
                let want = work
                    .refused(change)
                    .map(|reason| Error::Rejected { reason });
                assert_eq!(want, got, "{work:?} behind {behind:?}, {change:?}");
                let left = usize::from(work.writes() && want.is_none());
                assert_eq!(left, rows, "{work:?} behind {behind:?}, {change:?}");
                *(if want.is_some() {
                    &mut stopped
                } else {
                    &mut ran
                }) += 1;
            }
        }
    }
    assert_reached("calls stopped after their wait", stopped, 28);
    assert_reached("calls run after their wait", ran, 50);
}

/// Contract: a bundle retired while a call the program makes of it waits for memory stops the
/// call.
#[test]
fn a_bundle_gone_while_the_programs_own_call_waits_for_memory_stops_it() {
    for (seed, change) in [(5600, Change::Retire), (5601, Change::Supersede)] {
        once(seed, |rt| {
            let w = World::new(&rt, true);
            let hold = w.hold(Work::Call, Behind::Memory);
            let called = w.db.registered("web-1.0").expect("it is served");
            let got = Arc::new(Mutex::new(None));
            let answer = got.clone();
            let caller = rt.spawn("caller", move || {
                let called = called.call(1, &[], &CallOptions::default());
                *answer.lock().expect("no panic held it") = called.err();
            });
            w.reached("the wait for memory", |(_, waiting)| waiting > 0);
            w.change(change);
            finish(&rt, &hold).expect("the holding call ends");
            rt.join(caller);
            let want = (Work::Call.refused(change)).map(|reason| Error::Rejected { reason });
            assert_eq!(want, got.lock().expect("no panic held it").take());
        });
    }
}

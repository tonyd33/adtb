//! Contract: while `apply migrations` waits for a moment, the requests of a transaction open on a
//! connection pass those behind which they were sent that would begin one, each of which ends at
//! its deadline or waits for the switch; and a server serves the version the migration produced.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use adtb_testkit::scratch::Scratch;
use adtb_wire::wire::{Begin, read_txn};

use super::stop::nap;
use super::*;

const MORE: &str = "module shop
add type More = { id: Key mores }
add relation mores : More key id generate sequence
grant read mores to web
";
const COUNT: &str = "count(c for c in shop::customers)";
const DEADLINE_EXCEEDED: u64 = 80;
const TICK: Duration = Duration::from_millis(100);

fn text(text: &str, txn: Option<u64>, deadline: Option<i64>) -> Vec<u8> {
    let body = CallText {
        text: text.into(),
        format: wire::Format::Rows,
        credit: CREDIT,
        params: Vec::new(),
        options: CallOptions {
            txn,
            deadline,
            ..CallOptions::default()
        },
    };
    body.write().expect("the text encodes")
}

/// Take the final messages that arrive on `c` within `d`, by stream.
fn finals(c: &mut Client, d: Duration, into: &mut BTreeMap<u32, Message>) {
    let by = c.rt.now() + d;
    while let Some(m) = c.next_within(by.saturating_since(c.rt.now())) {
        if matches!(m.kind, Kind::End | Kind::Error) {
            into.insert(m.stream.0, m);
        }
    }
}

#[test]
fn an_open_transactions_requests_pass_those_a_migration_holds_and_the_server_serves_on() {
    let dir = Scratch::new("wire-switch", "0003");
    std::fs::write(dir.join("0003-more.adt"), MORE).expect("the file is written");
    let apply = format!(
        "apply migrations \"{}/0003-more.adt\"",
        dir.path().display()
    );
    let db = Arc::new(Mutex::new(None));
    let kept = db.clone();
    let prepare = move |_: &SimRuntime, db: Database<SimRuntime>| {
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(170, 1, Ending::Shutdown, prepare, move |rt, addr| {
        let db = db.lock().expect("unpoisoned").take().expect("prepared");
        let (mut c, _) = ready(rt, addr, None);
        c.message(1, Kind::Begin, &Begin::default().write());
        let ready_before = ready(rt, addr, None);
        let txn = read_txn(&c.next().body).expect("a transaction id");
        let applied = Arc::new(Mutex::new(None));
        let (out, on) = (applied.clone(), db.clone());
        let switch = rt.spawn("the migration", move || {
            let done = on.query_text(&apply, &[], &adtb::CallOptions::default());
            *out.lock().expect("unpoisoned") = Some(done.map(drop));
        });
        nap(rt, TICK);
        let wall = rt
            .wall()
            .duration_since(UNIX_EPOCH)
            .expect("past the epoch");
        let deadline = (wall + TICK).as_micros() as i64;
        // A client that leaves as its call waits keeps no switch from its moment.
        let mut left = ready_before.0;
        left.message(1, Kind::CallText, &text(COUNT, None, None));
        nap(rt, Duration::from_millis(10));
        left.close();
        c.message(3, Kind::CallText, &text(COUNT, None, None));
        c.message(5, Kind::CallText, &text(COUNT, None, Some(deadline)));
        let mut got = BTreeMap::new();
        finals(&mut c, TICK - Duration::from_millis(1), &mut got);
        assert_eq!(0, got.len(), "both wait: {got:?}");
        c.message(7, Kind::CallText, &text(COUNT, Some(txn), None));
        finals(&mut c, Duration::from_millis(20), &mut got);
        assert_eq!(vec![5, 7], got.keys().copied().collect::<Vec<_>>());
        let ended = reason(REJECTED, DEADLINE_EXCEEDED, &[]);
        assert_eq!(ended, error_of(&got[&5]));
        assert_eq!(1, end_of(&got[&7]).rows);
        assert!(applied.lock().expect("unpoisoned").is_none(), "it waits on");

        let commit = wire::Commit {
            txn,
            request: None,
            durability: None,
        };
        let ends = rt.now();
        c.message(9, Kind::Commit, &commit.write());
        // The server drains its connections before the migration returns.
        let more = "count(m for m in shop::mores)";
        let read = db.query_text(more, &[], &adtb::CallOptions::default());
        assert_eq!(Ok(()), read.map(drop), "it runs at the new version");
        let took = rt.now().saturating_since(ends);
        assert!(took < 2 * TICK, "it waits for nobody: {took:?}");
        rt.join(switch);
        finals(&mut c, TICK, &mut got);
        let applied = applied.lock().expect("unpoisoned").take();
        assert_eq!(Some(Ok(())), applied);
        assert!(end_of(&got[&9]).commit.is_some(), "it commits");
        // The switch ends the connection, and what waited on it with it.
        assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(&got[&3]));
        c.close();

        let (mut c, _) = ready(rt, addr, None);
        c.message(
            1,
            Kind::CallText,
            &text("count(m for m in shop::mores)", None, None),
        );
        assert_eq!(1, end_of(&until_final(&mut c, 1).1).rows);
        c.close();
        drop(db);
        Vec::new()
    });
}

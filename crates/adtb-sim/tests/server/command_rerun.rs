//! A served text of commands and writes whose last item waits for a writer, and so runs again: each
//! command runs once and answers once, and the rows commit the keys and the clock the first run
//! drew.

use std::sync::{Arc, Mutex};
use std::task::{Wake, Waker};
use std::time::{Duration, UNIX_EPOCH};

use adtb::runtime::{Clock, ThreadId, Threads};
use adtb::{
    CallOptions, Completion, Error, Log, Observation, OpenOptions, Task, TaskOptions, TxnOptions,
    Value,
};
use adtb_lang::types::{Base, Ty};
use adtb_sim::SimRuntime;
use adtb_simkit::api::{printed, query};
use adtb_simkit::open::{self, options};
use adtb_testkit::process::once;
use adtb_testkit::profile;

use crate::server_binding::sleep;

const SCHEMA: &str = "module shop
add module shop
add type Item = { id: Key items, name: Text, at: Instant }
add relation items : Item key id generate sequence default at = generate clock
";

const HELD: Duration = Duration::from_millis(500);

/// The commands around an insert, in the order they run. A dump fails when its target exists, so a
/// second run of one fails its text.
const SHAPES: [[&[&str]; 2]; 4] = [
    [&["dump to \"d\""], &[]],
    [
        &["dump to \"d\""],
        &["explain from i in shop::items select i.name"],
    ],
    [&[], &["explain from i in shop::items select i.name"]],
    [
        &[
            "explain from i in shop::items select i.name",
            "dump to \"d\"",
        ],
        &[
            "explain from i in shop::items select i.name",
            "explain from i in shop::items select i.id",
        ],
    ],
];

/// Drain `task`. Returns its completion and the rows it answered, or its failure.
fn drained(rt: &SimRuntime, task: &Task<SimRuntime>) -> Result<(Completion, usize), Error> {
    let waker = Waker::from(Arc::new(Unpark(rt.clone(), rt.current())));
    task.supply(usize::MAX);
    let mut rows = 0;
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => rows += b.rows().expect("a task of values").len(),
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(done) => return Ok((done, rows)),
        }
    }
}

struct Unpark(SimRuntime, ThreadId);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark(self.1);
    }
}

fn reran(rt: &SimRuntime, [before, after]: [&[&str]; 2], interactive: bool, case: &str) {
    let opts = OpenOptions {
        export_roots: vec![".".into()],
        ..options(2)
    };
    let db = open::opened(rt, "rerun.adt", &Log::new([SCHEMA]), &opts);
    let insert = |name: &str| format!("insert shop::items {{ name: \"{name}\" }}");
    let run = |text: &str| {
        (db.query_text(text, &[], &CallOptions::default()))
            .unwrap_or_else(|e| panic!("{text}: {e:?}"))
    };
    run(&insert("held"));
    let mut writer = db.begin(&TxnOptions::default()).expect("the writer begins");
    (writer.query_text(
        "delete i in shop::items where i.name == \"held\"",
        &[],
        &Default::default(),
    ))
    .expect("the writer deletes");

    let items = [
        insert("kept"),
        "delete i in shop::items where i.name == \"held\"".to_owned(),
    ];
    let mut text: Vec<&str> = before.to_vec();
    text.push(&items[0]);
    text.extend(after);
    text.push(&items[1]);
    let text = text.join("\n");
    let owner = db.role_authority().session("owner").expect("the owner");
    let got = Arc::new(Mutex::new(None));
    let (rt2, out) = (rt.clone(), got.clone());
    let served = rt.spawn("served", move || {
        let done = if interactive {
            let begun = owner.begin(&TxnOptions::default()).expect("a Begin");
            let Ok((Completion::Begun { txn }, _)) = drained(&rt2, &begun) else {
                panic!("the transaction begins");
            };
            let call = owner.submit_text_in(txn, &text, &[], TaskOptions::default());
            let done = drained(&rt2, &call.expect("the text is admitted"));
            let commit = owner.commit(txn, None, None).expect("a Commit");
            drained(&rt2, &commit).expect("it commits");
            done
        } else {
            let call = owner.submit_text(&text, &[], TaskOptions::default());
            drained(&rt2, &call.expect("the text is admitted"))
        };
        *out.lock().expect("unpoisoned") = Some(done);
    });
    sleep(rt, HELD);
    assert!(
        got.lock().expect("unpoisoned").is_none(),
        "{case}: the text waits for the writer"
    );
    let released = rt
        .wall()
        .duration_since(UNIX_EPOCH)
        .expect("past the epoch");
    writer.rollback().expect("the writer rolls back");
    rt.join(served);
    let done = got.lock().expect("unpoisoned").take();
    let (_, rows) = done
        .expect("the text ended")
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
    assert_eq!(
        before.len() + after.len(),
        rows,
        "{case}: one row of each command"
    );
    run(&insert("next"));
    let keys = query(
        &db,
        "from i in shop::items where i.name != \"held\" select i.id",
    );
    let drawn = ["items.key(2)", "items.key(3)"];
    assert_eq!(
        drawn.to_vec(),
        keys,
        "{case}: no run after the first draws a key"
    );
    let released = i64::try_from(released.as_micros()).expect("micros of a day this century");
    let released = ("t", Ty::Base(Base::Instant), Value::Instant(released));
    let earlier = "from i in shop::items where i.name == \"kept\" where i.at < t select i.id";
    let early = db.query_text(earlier, &[released], &CallOptions::default());
    let early = early.expect("the clock reads").items.remove(0);
    assert_eq!(
        vec!["items.key(2)"],
        printed(early),
        "{case}: the first run's clock"
    );
    db.close().expect("it closes");
}

#[test]
fn a_text_that_waits_after_its_commands_runs_each_once_and_keeps_its_first_keys_and_clock() {
    let explains = |shape: &[&[&str]; 2]| shape.concat().iter().any(|c| c.starts_with("explain"));
    let (mut alone, mut within) = (0, 0);
    for seed in profile::sweep(0..2) {
        for (n, shape) in SHAPES.into_iter().enumerate() {
            let case = format!("seed {seed}, shape {n}");
            once(seed, |rt| reran(&rt, shape, false, &case));
            alone += 1;
            // An `explain` runs in no interactive transaction.
            if !explains(&shape) {
                once(seed, |rt| {
                    reran(&rt, shape, true, &format!("{case}, interactive"));
                });
                within += 1;
            }
        }
    }
    assert!(
        alone >= SHAPES.len() && within >= 1,
        "{alone} and {within} cases"
    );
}

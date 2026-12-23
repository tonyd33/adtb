//! A write carrying a request id commits its record of the request with it: a crash leaves both or
//! neither, and a resend after the restart applies the write once.

use adtb::{Log, RequestId, RoleSession, TaskOptions};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::query;
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, count};

use crate::server_files::finish;

const SHOP: &str = r"module shop
add module shop
add type Item = { id: Key items, n: I64 }
add relation items : Item key id generate sequence
";

const WRITE: &str = "insert items { n: 1 }";

/// Each crash image of a request-numbered insert holds the row and the record of its request
/// both or neither; resent after the restart, the request leaves exactly one row.
#[test]
fn a_crash_leaves_a_requests_record_and_its_write_together() {
    let seed = 131;
    let id = || RequestId::new(*b"crash-request-id", 1).expect("a client id is not all zeros");
    let resend = |s: &RoleSession<SimRuntime>, rt: &SimRuntime| {
        let opts = TaskOptions {
            request: Some(id()),
            ..TaskOptions::default()
        };
        let task = s
            .submit_text(WRITE, &[], opts)
            .expect("the write is admitted");
        finish(rt, &task).expect("the write commits");
    };
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        opened(&rt, FILE, &Log::new([SHOP]), &options(2));
    });
    let mut sim = Sim::with_files(seed, Config::default(), sim.files());
    sim.record();
    let start = sim.recording().len();
    run(&mut sim, |rt| {
        let db = opened(&rt, FILE, &Log::new([SHOP]), &options(2));
        let owner = db.role_authority().session("owner").expect("a session");
        resend(&owner, &rt);
    });
    let recording = sim.recording();
    let end = recording.len();
    let samples = usize::try_from(count(10)).expect("the crash sample count fits usize");
    let mut events: Vec<_> = (start..=end)
        .step_by((end - start).div_ceil(samples).max(1))
        .collect();
    if events.last() != Some(&end) {
        events.push(end);
    }
    let (mut committed, mut absent) = (0, 0);
    for event in events {
        let at = seed + event as u64;
        let files = recording.images(event, 1, at).swap_remove(0);
        let mut recovered = Sim::with_files(at, Config::default(), files);
        run(&mut recovered, |rt| {
            let db = opened(&rt, FILE, &Log::new([SHOP]), &options(2));
            let rows = query(&db, "count(i for i in items)");
            let records = query(&db, "count(r for r in catalog::requests)");
            assert!(
                rows == ["0"] || rows == ["1"],
                "seed={seed} event={event}: {rows:?} rows"
            );
            assert_eq!(rows, records, "seed={seed} event={event}");
            committed += usize::from(rows == ["1"]);
            absent += usize::from(rows == ["0"]);
            let owner = db.role_authority().session("owner").expect("a session");
            resend(&owner, &rt);
            let after = (
                query(&db, "count(i for i in items)"),
                query(&db, "count(r for r in catalog::requests)"),
            );
            assert!(
                after.0 == ["1"] && after.1 == ["1"],
                "seed={seed} event={event}: the resend leaves rows and records {after:?}"
            );
        });
    }
    assert_reached("a crash image holding the write", committed, 1);
    assert_reached("a crash image without the write", absent, 1);
}

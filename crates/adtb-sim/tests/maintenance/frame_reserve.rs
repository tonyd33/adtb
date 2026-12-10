//! The pool's frame reserve at its least: a database opened with the smallest pool its workers
//! allow runs writes that split its trees beside the checkpointer, the background scrub and the
//! background vacuum, and no page-in finds every frame latched.

use std::time::Duration;

use adtb::Log;
use adtb::OpenOptions;
use adtb::runtime::Runtime;
use adtb::testing::Knobs;
use adtb_sim::{Match, Sim};
use adtb_simkit::{api, open};
use adtb_sys::runtime::OpKind;
use adtb_testkit::common;
use adtb_testkit::profile::sweep;

const SCHEMA: &str = r"module app
add module app
add type Item { id: Key items, n: I64, t: Text }
  = A { a: I64 }
  | B { b: I64 }
add relation items : Item key id generate sequence
  index (n)
  index (t)
";

const FILE: &str = "reserve.adt";
/// The rounds of writes a case runs, each splitting the trees and making the relation due a
/// vacuum.
const ROUNDS: i64 = 6;

/// The threads beside the caller's that latch pages, by the name each runs under.
const DAEMONS: [&str; 3] = ["checkpoint", "background", "vacuum"];

/// What one case reached: the page-ins that found every frame latched, and the reads and writes
/// of the data file each daemon made, each under a latch of the page.
fn case(seed: u64) -> (u64, [u64; 3]) {
    let mut sim = Sim::new(seed, adtb_sim::Config::default());
    let mut reached = None;
    adtb_testkit::process::run(&mut sim, |rt| {
        let options = OpenOptions {
            pool_bytes: Some(1),
            testing: Knobs::default()
                .with_segment_size(64 * 1024)
                .with_checkpoint_every(32 * 1024)
                .with_sweep_lag(4),
            ..open::options(1)
        };
        let pages = Match::kinds([OpKind::Read, OpKind::Write])
            .containing(FILE)
            .except(Match::any().containing("-log/"));
        let reads = DAEMONS.map(|t| rt.counted(pages.clone().on_thread(t)));
        let db = open::opened(&rt, FILE, &Log::new([SCHEMA]), &options);
        api::results(
            &db,
            "set setting ScrubInterval = { every: Some { value: 1ms } }",
        );
        api::results(&db, "set setting VacuumBudget = { io: 1.0, cpu: 1.0 }");
        for round in 0..ROUNDS {
            let rows: String = (0..40)
                .map(|i| {
                    let k = round * 40 + i;
                    let c = ["A { a", "B { b"][(k % 2) as usize];
                    let t = "x".repeat(200 + (k * 37 % 300) as usize);
                    format!(
                        "insert items.{c}: 0, n: {}, t: \"{t}{k}\" }}\n",
                        k * 7919 % 1000
                    )
                })
                .collect();
            api::results(&db, &rows);
            api::results(
                &db,
                "update i in items.A set A { i with n: i.n + 1 }\n\
                 update i in items.B set B { i with n: i.n + 1 }",
            );
            api::results(
                &db,
                &format!("delete i in items where i.n % 5 == {}", round % 5),
            );
            common::sleep(&rt, &mut rt.io(), Duration::from_millis(50));
        }
        reached = Some((db.testing().pool_exhausted(), reads.map(|c| c.get())));
        db.close().expect("the database closes");
    });
    reached.expect("the case ran")
}

#[test]
fn no_page_in_finds_every_frame_latched_at_the_smallest_pool_beside_every_daemon() {
    let mut read = [0; 3];
    for seed in sweep(0..4) {
        let (exhausted, reads) = case(seed);
        assert_eq!(
            0, exhausted,
            "seed {seed}: page-ins that found every frame latched"
        );
        for (total, n) in read.iter_mut().zip(reads) {
            *total += n;
        }
    }
    for (thread, n) in DAEMONS.iter().zip(read) {
        assert!(
            n >= 1,
            "{thread} read or wrote the data file {n} times, under the floor of 1"
        );
    }
}

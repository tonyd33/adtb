//! The pool's frame reserve at its least: a database opened with the smallest pool its workers
//! allow runs writes that split its trees beside the checkpointer, the background scrub, the
//! background vacuum and a reindex job, no page-in finds every frame latched, and every read or
//! write of the data file is on the caller, a worker or a thread the registry counts as latching.

use std::time::Duration;

use adtb::Log;
use adtb::OpenOptions;
use adtb::runtime::Runtime;
use adtb::testing::Knobs;
use adtb_sim::{Match, Sim};
use adtb_simkit::{api, open};
use adtb_store::daemon::Role;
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

/// The workers the database opens with.
const WORKERS: usize = 1;

/// The threads the case drives to read the data file.
const DRIVEN: [Role; 4] = [
    Role::Checkpoint,
    Role::Background,
    Role::Vacuum,
    Role::Reindex,
];

/// What one case reached.
struct Reached {
    /// The page-ins that found every frame latched.
    exhausted: u64,
    /// The reads and writes of the data file each driven thread made, each under a latch of the
    /// page.
    driven: [u64; 4],
    /// The reads and writes of the data file on threads other than the caller, the workers and
    /// those the registry counts as latching.
    uncounted: u64,
}

fn case(seed: u64) -> Reached {
    let mut sim = Sim::new(seed, adtb_sim::Config::default());
    let mut reached = None;
    adtb_testkit::process::run(&mut sim, |rt| {
        let options = OpenOptions {
            pool_bytes: Some(1),
            testing: Knobs::default()
                .with_segment_size(64 * 1024)
                .with_checkpoint_every(32 * 1024)
                .with_sweep_lag(4),
            ..open::options(WORKERS)
        };
        let pages = Match::kinds([OpKind::Read, OpKind::Write])
            .containing(FILE)
            .except(Match::any().containing("-log/"));
        let reads = DRIVEN.map(|r| rt.counted(pages.clone().on_thread(r.name())));
        let counted = (Role::ALL.iter())
            .filter(|r| r.latches())
            .map(|r| r.name().to_owned())
            .chain((0..WORKERS).map(|i| format!("morsel worker {i}")))
            .chain(["main".to_owned()]);
        let uncounted =
            rt.counted(counted.fold(pages, |m, t| m.except(Match::any().on_thread(&t))));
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
            if round == ROUNDS / 2 {
                api::results(&db, "reindex items");
            }
            common::sleep(&rt, &mut rt.io(), Duration::from_millis(50));
        }
        reached = Some(Reached {
            exhausted: db.testing().pool_exhausted(),
            driven: reads.map(|c| c.get()),
            uncounted: uncounted.get(),
        });
        db.close().expect("the database closes");
    });
    reached.expect("the case ran")
}

#[test]
fn smallest_pool_page_ins_find_a_frame_and_only_counted_threads_read_the_file() {
    let mut read = [0; 4];
    for seed in sweep(0..4) {
        let reached = case(seed);
        assert_eq!(
            0, reached.exhausted,
            "seed {seed}: page-ins that found every frame latched"
        );
        assert_eq!(
            0, reached.uncounted,
            "seed {seed}: reads and writes of the data file on a thread the reserve does not count"
        );
        for (total, n) in read.iter_mut().zip(reached.driven) {
            *total += n;
        }
    }
    for (role, n) in DRIVEN.iter().zip(read) {
        assert!(
            n >= 1,
            "{} read or wrote the data file {n} times, under the floor of 1",
            role.name()
        );
    }
}

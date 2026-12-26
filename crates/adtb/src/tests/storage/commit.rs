//! Pairs of rows committed through the database under failed writes and forces and under
//! crashes: every acknowledged pair is kept, and none is half applied.

use adtb_testkit::process;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use crate::runtime::{OpKind, Runtime};
use adtb_sim::{Config, Match, Sim, SimRuntime};

use crate::test_world::api;
use crate::test_world::open;
use adtb_testkit::profile::assert_reached;
use adtb_testkit::{crash, search};

use crash::silence_fatal_panics;

const COMMIT_SCHEMA: &str = r"module app
add module app
add type Row = { id: Key rows, name: Text }
add relation rows : Row key id generate sequence
";

const COMMIT_PAIRS: [&str; 3] = [
    r#"insert rows { id: rows.key(10), name: "seed-a" }
       insert rows { id: rows.key(11), name: "seed-b" }"#,
    r#"insert rows { id: rows.key(20), name: "first-a" }
       insert rows { id: rows.key(21), name: "first-b" }"#,
    r#"insert rows { id: rows.key(30), name: "second-a" }
       insert rows { id: rows.key(31), name: "second-b" }"#,
];

fn public_commit_db<R: Runtime>(rt: R) -> crate::Database<R> {
    let mut opts = open::options(1);
    opts.pool_bytes = Some(1024 * 1024);
    open::open(&rt, "commit.adt", &crate::Log::new([COMMIT_SCHEMA]), &opts)
        .expect("the commit fixture opens")
}

fn commit_pair<R: Runtime>(
    db: &crate::Database<R>,
    text: &str,
    before_commit: impl FnOnce(),
) -> crate::Position {
    let mut tx = db.begin(&crate::TxnOptions::default()).expect("begin");
    tx.query_text(text, &[], &crate::TxnCallOptions::default())
        .expect("insert both rows");
    before_commit();
    tx.commit(None).expect("acknowledge both rows")
}

#[derive(Clone, Copy, Debug)]
enum CommitStage {
    Statements,
    Commit,
}

#[derive(Default)]
struct PublicCommitSeen {
    attempted: usize,
    acknowledged: Vec<crate::Position>,
    /// The ops numbered when each commit was attempted, and when it returned.
    commits: Vec<(u64, Option<u64>)>,
}

impl PublicCommitSeen {
    /// Returns the stage op `at` was submitted in.
    fn stage(&self, at: u64) -> CommitStage {
        let live = |&(start, end): &(u64, Option<u64>)| start <= at && end.is_none_or(|e| at < e);
        if self.commits.iter().any(live) {
            CommitStage::Commit
        } else {
            CommitStage::Statements
        }
    }
}

fn recovered_commit_prefix(files: search::Files, acknowledged: usize, attempted: usize, at: u64) {
    const PREFIXES: [&[&str]; 3] = [
        &[
            r#"{ id: rows.key(10), name: "seed-a" }"#,
            r#"{ id: rows.key(11), name: "seed-b" }"#,
        ],
        &[
            r#"{ id: rows.key(10), name: "seed-a" }"#,
            r#"{ id: rows.key(11), name: "seed-b" }"#,
            r#"{ id: rows.key(20), name: "first-a" }"#,
            r#"{ id: rows.key(21), name: "first-b" }"#,
        ],
        &[
            r#"{ id: rows.key(10), name: "seed-a" }"#,
            r#"{ id: rows.key(11), name: "seed-b" }"#,
            r#"{ id: rows.key(20), name: "first-a" }"#,
            r#"{ id: rows.key(21), name: "first-b" }"#,
            r#"{ id: rows.key(30), name: "second-a" }"#,
            r#"{ id: rows.key(31), name: "second-b" }"#,
        ],
    ];
    let mut reopened = Sim::with_files(83, Config::default(), files);
    let rows = process::run(&mut reopened, |rt| {
        let db = public_commit_db(rt);
        let mut results = db
            .query_text(
                "from r in rows select { id: r.id, name: r.name }",
                &[],
                &crate::CallOptions::default(),
            )
            .expect("read recovered rows");
        assert_eq!(1, results.items.len(), "one recovered result at {at}");
        api::sorted(results.items.remove(0))
    });
    let recovered = PREFIXES
        .iter()
        .position(|prefix| rows.iter().map(String::as_str).eq(prefix.iter().copied()))
        .unwrap_or_else(|| panic!("partial or phantom rows at {at}: {rows:?}"));
    assert!(
        (acknowledged..=attempted).contains(&recovered),
        "failure {at}: {acknowledged} acknowledged transactions, {attempted} attempted transactions, recovered prefix {recovered}"
    );
}

#[test]
fn public_commits_preserve_acknowledged_pairs_under_write_and_sync_failure() {
    silence_fatal_panics();
    let seed = 83;
    let seen = Arc::new(Mutex::new(PublicCommitSeen::default()));
    let mut initial = Sim::new(seed, Config::default());
    let seed_ack = process::run(&mut initial, |rt| {
        let db = public_commit_db(rt);
        commit_pair(&db, COMMIT_PAIRS[0], || {})
    });
    assert!(seed_ack.lsn > 0, "the seed is publicly acknowledged");
    let files = initial.files();
    let workload = |rt: &SimRuntime| {
        *seen.lock().unwrap() = PublicCommitSeen::default();
        let db = public_commit_db(rt.clone());
        rt.arm(Match::kinds([OpKind::Write, OpKind::Sync]));
        let numbered = || rt.numbered().kinds().len() as u64;
        for text in &COMMIT_PAIRS[1..] {
            let position = commit_pair(&db, text, || {
                let mut seen = seen.lock().unwrap();
                seen.attempted += 1;
                seen.commits.push((numbered(), None));
            });
            let mut seen = seen.lock().unwrap();
            seen.acknowledged.push(position);
            seen.commits.last_mut().unwrap().1 = Some(numbered());
        }
        rt.disarm();
    };
    let mut baseline = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut baseline, |rt| workload(&rt));
    assert_eq!(
        2,
        seen.lock().unwrap().attempted,
        "both commits are attempted"
    );
    assert_eq!(
        2,
        seen.lock().unwrap().acknowledged.len(),
        "both commits return"
    );
    recovered_commit_prefix(baseline.files(), 2, 2, u64::MAX);
    let (mut writes, mut syncs, mut before_ack, mut after_ack) = (0, 0, 0, 0);
    let mut committing = 0;
    let mut positions = BTreeSet::new();
    search::each_fatal_failure(&files, seed, 4, &[], &workload, &mut |failed| {
        assert_eq!(None, failed.out, "failure {}: {}", failed.at, failed.struck);
        assert!(positions.insert(failed.at), "a distinct failure position");
        match failed.struck.kind() {
            OpKind::Write => writes += 1,
            OpKind::Sync => syncs += 1,
            other => panic!("the search only fails writes and file forces, not {other:?}"),
        }
        let (acked, attempted, stage) = {
            let seen = seen.lock().unwrap();
            (
                seen.acknowledged.clone(),
                seen.attempted,
                seen.stage(failed.at),
            )
        };
        committing += usize::from(
            failed.struck.kind() == OpKind::Sync && matches!(stage, CommitStage::Commit),
        );
        eprintln!(
            "failure {} {:?}: struck {stage:?}; acknowledged {}, attempted {attempted}",
            failed.at,
            failed.struck.kind(),
            acked.len()
        );
        assert!(
            acked.len() <= attempted && attempted <= acked.len() + 1 && attempted <= 2,
            "the external commit ledger"
        );
        match acked.len() {
            0 => before_ack += 1,
            1 => after_ack += 1,
            n => panic!("failure {} returned {n} new acknowledgements", failed.at),
        }
        for position in &acked {
            assert!(
                position.lsn > seed_ack.lsn,
                "failure {}: {position:?}",
                failed.at
            );
        }
        recovered_commit_prefix(failed.files, acked.len(), attempted, failed.at);
    });
    assert_reached("distinct failure positions", positions.len(), 3);
    assert_reached("failed writes", writes, 1);
    assert_reached("failed file forces", syncs, 1);
    assert_reached(
        "a commit whose force of its logged record failed",
        committing,
        1,
    );
    assert_reached("fatal before the first new acknowledgement", before_ack, 1);
    assert_reached("fatal after an earlier acknowledgement", after_ack, 1);
}

#[test]
fn public_commits_preserve_acknowledged_pairs_under_crashes_at_sampled_events() {
    let seed = 83;
    let mut initial = Sim::new(seed, Config::default());
    process::run(&mut initial, |rt| {
        let db = public_commit_db(rt);
        commit_pair(&db, COMMIT_PAIRS[0], || {});
    });
    let files = initial.files();
    let attempts = Mutex::new(Vec::new());
    let acks = Mutex::new(Vec::new());
    let (mut before_ack, mut after_ack, mut in_commit, mut images) = (0, 0, 0, 0);
    let mut events = BTreeSet::new();
    search::each_crash_image(
        &files,
        seed,
        3,
        2,
        Box::new(|rt| {
            let db = public_commit_db(rt.clone());
            rt.arm(Match::any());
            for text in &COMMIT_PAIRS[1..] {
                commit_pair(&db, text, || {
                    attempts.lock().unwrap().push(rt.recorded());
                });
                acks.lock().unwrap().push(rt.recorded());
            }
            rt.disarm();
            let acked = acks.lock().unwrap().clone();
            acked
                .into_iter()
                .chain(attempts.lock().unwrap().clone())
                .collect()
        }),
        &mut |at, image| {
            let acknowledged = acks.lock().unwrap().iter().filter(|&&e| e <= at).count();
            let attempted = attempts
                .lock()
                .unwrap()
                .iter()
                .filter(|&&e| e <= at)
                .count();
            events.insert(at);
            images += 1;
            match acknowledged {
                0 => before_ack += 1,
                _ => after_ack += 1,
            }
            if attempted > acknowledged {
                in_commit += 1;
            }
            recovered_commit_prefix(image, acknowledged, attempted, at as u64);
        },
    );
    assert_eq!(2, acks.lock().unwrap().len(), "both commits return");
    assert_reached("crash events", events.len(), 3);
    assert_reached("crash images", images, 3);
    assert_reached("crash before the first new acknowledgement", before_ack, 1);
    assert_reached("crash after an earlier acknowledgement", after_ack, 1);
    assert_reached("crash inside a commit", in_commit, 1);
}

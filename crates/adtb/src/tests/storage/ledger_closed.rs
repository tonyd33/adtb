//! The verify of the ledger of a closed file, which only reads: over every image a crash leaves of
//! a run and over files damaged a byte at a time, the file and its log keep their bytes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Config, Match, Sim, SimRuntime};
use adtb_testkit::profile::{assert_reached, count};
use adtb_testkit::{Rng, process, search};

use crate::api::verified_closed;
use crate::runtime::Runtime as _;
use crate::test_world::{api, open};
use crate::{CallOptions, Database, Log, OpenOptions, VerifyFileError};
use adtb_store::storage::{Options, Pager};

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

fn sleep(rt: &SimRuntime, ms: u64) {
    adtb_testkit::common::sleep(rt, &mut rt.io(), Duration::from_millis(ms));
}

fn run(db: &Database<SimRuntime>, text: &str) -> Vec<String> {
    let done = db.query_text(text, &[], &CallOptions::default());
    let mut done = done.unwrap_or_else(|e| panic!("`{text}` runs: {e:?}"));
    done.items.pop().map(api::printed).unwrap_or_default()
}

fn insert(db: &Database<SimRuntime>, id: u64) {
    run(
        db,
        &format!(r#"insert users {{ id: users.key({id}), name: "u" }}"#),
    );
}

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

/// Returns the digest `ledger digest` exports on `db`.
fn export(db: &Database<SimRuntime>) -> Vec<u8> {
    let rows = run(db, "ledger digest");
    let hex = (rows[0].strip_prefix("{ digest: 0x"))
        .and_then(|r| r.strip_suffix(" }"))
        .unwrap_or_else(|| panic!("`{{ digest: 0x... }}`: {rows:?}"));
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// Returns a device holding a closed database with a sealed block, and a digest it exported.
fn seeded() -> (search::Files, Vec<u8>) {
    let mut sim = Sim::new(1, Config::default());
    let digest = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &open::options(2));
        insert(&db, 0);
        sleep(&rt, 1100);
        let digest = export(&db);
        db.close().expect("the database closes");
        digest
    });
    (sim.files(), digest)
}

/// Verify the ledger of the closed file of `files` against `digest`, checking that every file
/// keeps its bytes.
fn verify(
    files: &search::Files,
    digest: &[u8],
    what: &str,
) -> Result<Vec<String>, VerifyFileError> {
    let mut sim = Sim::with_files(1, Config::default(), files.clone());
    let got = process::run(&mut sim, |rt| {
        let got = verified_closed(&rt, open::FILE, digest);
        assert_eq!(0, rt.files_open(), "{what}: every file is closed");
        got
    });
    let after = sim.files();
    let names = |f: &search::Files| f.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(files), names(&after), "{what}: the files");
    for (name, bytes) in files {
        assert!(*bytes == after[name], "{what}: {name} changed");
    }
    got
}

/// Returns `digest` with a bit of its hash flipped, and what a verify finds against it.
fn other(digest: &[u8]) -> (Vec<u8>, Vec<String>) {
    let mut edited = digest.to_vec();
    *edited.last_mut().expect("a digest holds bytes") ^= 1;
    let block = u64::from_le_bytes(
        digest[..8]
            .try_into()
            .expect("a digest leads with a number"),
    );
    let found = format!("block {block}: its digest differs from the digest given");
    (edited, vec![found])
}

/// Contract: a verify of a closed file changes no byte of it. It answers over a file closed
/// cleanly and refuses one an open would replay a record into, which it answers over once a plain
/// open has recovered and closed it.
#[test]
fn a_verify_of_a_crashed_file_changes_nothing_and_refuses_one_an_open_replays_into() {
    let (files, first) = seeded();
    let (mut refused, mut answered, mut replayed, mut edits) = (0, 0, 0, 0);
    let digests = Arc::new(Mutex::new(vec![(0, first)]));
    let clean = Arc::new(Mutex::new(Vec::new()));
    let workload = {
        let (digests, clean) = (digests.clone(), clean.clone());
        Box::new(move |rt: &SimRuntime| {
            rt.arm(Match::any());
            for round in 0..2 {
                let db = open::opened(rt, open::FILE, &Log::default(), &no_create());
                insert(&db, 10 * round + 1);
                if round == 0 {
                    run(&db, r#"compact into "copy.adt""#);
                    while !api::query(&db, "sys::jobs").is_empty() {
                        sleep(rt, 20);
                    }
                }
                insert(&db, 10 * round + 2);
                sleep(rt, 1100);
                let digest = export(&db);
                digests.lock().unwrap().push((rt.recorded(), digest));
                insert(&db, 10 * round + 3);
                db.close().expect("the database closes");
                clean.lock().unwrap().push(rt.recorded());
            }
            clean.lock().unwrap().clone()
        })
    };
    search::each_distinct_crash_image(&files, 0, count(12), 1, workload, &mut |events, image| {
        let at = *events.end();
        let what = format!("event {at}");
        let digests = digests.lock().unwrap();
        let (_, digest) = (digests.iter().rev())
            .find(|(recorded, _)| *recorded <= at)
            .expect("the first digest was exported before the run");
        let got = verify(&image, digest, &what);
        let mut sim = Sim::with_files(at as u64, Config::default(), image);
        let applied = process::run(&mut sim, |rt| {
            let opened = Pager::open(rt, &Options::new(open::FILE));
            let (pager, opening) = opened.unwrap_or_else(|e| panic!("{what}: it opens: {e}"));
            let applied = opening.recovery().expect("the open recovered").applied;
            drop(opening);
            pager.close();
            applied
        });
        replayed += usize::from(applied > 0);
        let closed = (clean.lock().unwrap().iter()).any(|end| events.contains(end));
        match got {
            Ok(found) => {
                assert_eq!(Vec::<String>::new(), found, "{what}");
                assert_eq!(0, applied, "{what}: an answer needs no replay");
                answered += 1;
            }
            Err(VerifyFileError::Unrecovered) => {
                assert!(!closed, "{what}: a clean close needs no recovery");
                refused += 1;
            }
            Err(e) => panic!("{what}: {e}"),
        }
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, open::FILE, &Log::default(), &no_create());
            db.close().expect("the database closes");
        });
        let recovered = verify(&sim.files(), digest, &what);
        let found = recovered.unwrap_or_else(|e| panic!("{what}, recovered: {e}"));
        assert_eq!(Vec::<String>::new(), found, "{what}, recovered");
        if std::mem::replace(&mut edits, 1) > 0 {
            return;
        }
        let (edited, want) = other(digest);
        let found = verify(&sim.files(), &edited, &what);
        let found = found.unwrap_or_else(|e| panic!("{what}, another digest: {e}"));
        assert_eq!(want, found, "{what}, another digest");
    });
    assert_reached("a verify that finds something", edits, 1);
    assert_reached("a file refused", refused, 4);
    assert_reached("a crashed or closed file answered", answered, 2);
    assert_reached("a file an open replays a record into", replayed, 4);
}

/// Contract: a verify of a closed file changes no byte of it whatever page or log block is
/// damaged.
#[test]
fn a_verify_of_a_damaged_closed_file_changes_nothing() {
    let (files, digest) = seeded();
    let mut rng = Rng::new(7);
    let names: Vec<&String> = files.keys().collect();
    let (mut answered, mut cases) = (0, 0);
    for case in 0..count(64) {
        let mut edited = files.clone();
        let name = *rng.pick(&names);
        let bytes = edited.get_mut(name).expect("the file is there");
        let written: Vec<usize> = (0..bytes.len() / 4096)
            .filter(|b| bytes[b * 4096..(b + 1) * 4096].iter().any(|&x| x != 0))
            .collect();
        let at = *rng.pick(&written) * 4096 + rng.below(4096) as usize;
        bytes[at] ^= 1 << rng.below(8);
        let what = format!("case {case}, byte {at} of {name}");
        answered += verify(&edited, &digest, &what).iter().count();
        cases += 1;
    }
    assert_reached("damaged files", cases, 1);
    assert_reached("damage that stops the verify", cases - answered, 1);
}

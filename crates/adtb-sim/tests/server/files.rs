//! File scans of CSV and NDJSON files, loads from them, and temp relations, through the
//! in-process API of the engine.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::once;
use adtb_testkit::scratch::Scratch;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb::runtime::{IoError, OpKind};
use adtb::testing::Step;
use adtb::{
    CallOptions, Database, Error, Limit, Log, OpenOptions, QueryMemory, RejectReason, RetryReason,
    TaskOptions, TxnCallOptions, TxnOptions,
};
use adtb_sim::{Action, Match, Plan, SimRuntime};

use adtb_simkit::open::options;
use adtb_testkit::common::sleep;
use api::{failure, in_txn, in_txn_results, query, result, results, sorted};

use crate::server_files::finish;

const SCHEMA: &str = r"module test
add module test
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Via = Email { addr: Text } | Phone { num: Text }
add type Level = Low | High
add type Point = { x: I32, y: I32 }
add type Wide = { id: I64, name: Text, nick: Option Text, owner: Key users, level: Level,
              pos: Point, via: Via, amount: Decimal 2, ratio: F64 }
add type Small = { id: I64, name: Text }
add type Named = { name: Text }
add type Identity { id: Key identities, user: Key users } = Google { gid: Text } | Apple { sub: Text }
add relation identities : Identity key id generate sequence
add relation outs : Small key id
add type Nick = { id: I64, nick: Option Text }
add type Contact = { id: I64, via: Via }
add type Staged = { line: I64, id: I64, name: Text }
add type Measure = { x: F64 }
add type Pair = { a: I64, b: I64 }
add type Order = { user: Key users, n: I64 }
add relation out_rejects : RejectedRow key (load, line)
";

/// The memory each query of [`with_db`] runs in.
const MEMORY: usize = 4 << 20;

/// Returns a new scratch directory labelled `name`, holding
/// each file of `files` by its relative name.
fn dir(name: &str, files: &[(&str, &str)]) -> Scratch {
    let at = Scratch::new("files", name);
    for (file, text) in files {
        let path = at.join(file);
        std::fs::create_dir_all(path.parent().expect("a file has a directory"))
            .expect("the directory is made");
        std::fs::write(&path, text).expect("the file is written");
    }
    at
}

/// Run `body` over a fresh database whose file scans read under `root`, holding users 1 `ann`
/// and 2 `bo`.
fn with_db<T>(root: &Path, body: impl FnOnce(&SimRuntime, &Database<SimRuntime>) -> T) -> T {
    once(0, |rt| {
        rt.take_in(root, &|_| true);
        let opts = OpenOptions {
            file_root: Some(root.to_path_buf()),
            file_roots: vec![root.to_path_buf()],
            export_roots: vec![root.to_path_buf()],
            query_memory: QueryMemory::default().with_per_query(Some(MEMORY as u64)),
            ..options(2)
        };
        let db =
            open::open(&rt, "files.adt", &Log::new([SCHEMA]), &opts).expect("the database opens");
        results(
            &db,
            r#"insert users { id: users.key(1), name: "ann" }
               insert users { id: users.key(2), name: "bo" }"#,
        );
        body(&rt, &db)
    })
}

/// Returns the rows of the one result of `text`, printed and sorted.
fn rows(db: &Database<SimRuntime>, text: &str) -> Vec<String> {
    sorted(result(db, text))
}

/// Returns the file, line and detail of the `BadInput` rejection `e`.
fn bad_input(e: Error) -> (String, i64, String) {
    match e {
        Error::Rejected {
            reason:
                RejectReason::BadInput {
                    source,
                    line,
                    detail,
                },
        } => (source, line, detail),
        other => panic!("not bad input: {other:?}"),
    }
}

fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|x| (*x).to_owned()).collect()
}

#[test]
fn a_listing_an_open_or_a_read_the_device_fails_fails_the_scan() {
    let root = dir("faults", &[("s.csv", "id,name\n1,ann\n")]);
    with_db(&root, |rt, db| {
        for (kind, named) in [
            (OpKind::List, "*.csv"),
            (OpKind::Open, "s.csv"),
            (OpKind::Read, "s.csv"),
        ] {
            let on = Match::kind(kind).prefixed(root.to_str().expect("a text path"));
            rt.plan(Plan::new().rule(on, Action::Fail(IoError::Failed)));
            let (source, line, _) = bad_input(failure(db, r#"read_csv("*.csv", Small)"#));
            assert_eq!((named, 0), (source.as_str(), line), "{kind:?}");
        }
    });
}

/// Contract: a scan holds of a file no more than a record and the rows it makes, and one whose
/// record or rows pass the grant of its statement is refused by the limit.
#[test]
fn a_file_is_read_within_the_grant_of_its_statement() {
    let same = format!("id,name\n{}", "1,ann\n".repeat(MEMORY / 4));
    let long = format!("id,name\n1,{}\n", "a".repeat(MEMORY));
    let root = dir("grant", &[("same.csv", &same), ("long.csv", &long)]);
    with_db(&root, |_, db| {
        let bounded = |file: &str| {
            let text = format!("count(r for r in read_csv(\"{file}\", Small))");
            db.query_text(&text, &[], &CallOptions::default()).map(drop)
        };
        assert_eq!(Ok(()), bounded("same.csv"));
        let limit = RejectReason::StatementLimit {
            limit: Limit::Memory {
                bytes: MEMORY as i64,
            },
        };
        assert_eq!(Err(Error::Rejected { reason: limit }), bounded("long.csv"));
    });
}

#[test]
fn a_file_that_changes_within_a_transaction_aborts_it_with_file_changed() {
    let root = dir("changed", &[("s.csv", "id,name\n1,ann\n")]);
    with_db(&root, |rt, db| {
        let mut t = db
            .begin(&TxnOptions::default())
            .expect("a transaction begins");
        let scan = r#"from r in read_csv("s.csv", Small) select r.name"#;
        assert_eq!(strings(&[r#""ann""#]), in_txn(&mut t, scan));
        assert_eq!(
            strings(&[r#""ann""#]),
            in_txn(&mut t, scan),
            "the same files read again"
        );
        std::fs::write(root.join("s.csv"), "id,name\n1,bo\n").expect("the file is rewritten");
        rt.take_in(&root, &|_| true);
        let e = t
            .query_text(scan, &[], &TxnCallOptions::default())
            .expect_err("a changed file aborts the transaction");
        assert!(
            matches!(
                &e,
                Error::Retry {
                    reason: RetryReason::FileChanged { path }
                } if path == "s.csv"
            ),
            "{e:?}"
        );
        adtb_testkit::refused_as(
            t.commit(None),
            &Error::Retry {
                reason: RetryReason::FileChanged {
                    path: "s.csv".to_owned(),
                },
            },
            "file s.csv changed while it was read; retry",
        );
        assert_eq!(
            strings(&[r#""bo""#]),
            rows(db, scan),
            "a later transaction reads the new file"
        );
    });
}

/// Assert that `e` is a `FileChanged` retry naming `path`.
fn assert_file_changed(e: &Error, path: &str) {
    assert!(
        matches!(
            e,
            Error::Retry {
                reason: RetryReason::FileChanged { path: p }
            } if p == path
        ),
        "{e:?}"
    );
}

/// A file read is pinned whatever fails the statement: a record, a header, the body at a record
/// or the grant.
#[test]
fn a_file_a_failed_statement_read_stays_pinned_for_its_transaction() {
    let scan = r#"from r in read_csv("s.csv", Small) select r.name"#;
    let body = r#"insert outs from (from r in read_csv("s.csv", Small)
                                   select Small { id: 1 / r.id, name: r.name })"#;
    let long = "a".repeat(MEMORY);
    for (text, statement, why) in [
        (
            "id,name\nx,ann\n",
            scan,
            "s.csv:1: column `id`: at byte 0: expected a digit",
        ),
        (
            "id,id\n1,ann\n",
            scan,
            "s.csv:0: the header names column `id` twice",
        ),
        ("id,name\n0,ann\n", body, "fault `DivisionByZero`"),
        (
            &format!("id,name\n1,{long}\n"),
            scan,
            "the statement exceeded its memory limit of 4194304 bytes",
        ),
    ] {
        let root = dir("pinned-on-failure", &[("s.csv", text)]);
        with_db(&root, |rt, db| {
            let mut t = (db.begin(&TxnOptions::default())).expect("a transaction begins");
            let mut fails = |text| {
                let run = t.query_text(text, &[], &TxnCallOptions::default());
                run.expect_err("the statement fails")
            };
            assert_eq!(why, fails(statement).to_string());
            std::fs::write(root.join("s.csv"), "id,name\n1,bo\n").expect("the file is rewritten");
            rt.take_in(&root, &|_| true);
            assert_file_changed(&fails(scan), "s.csv");
        });
    }
}

/// Contract: a text that waits and goes on sees each file as a command of it first read it, or
/// fails with `FileChanged`.
#[test]
fn a_file_a_command_read_stays_pinned_while_its_text_waits() {
    let scan = r#"from r in read_csv("s.csv", Small) select r.name"#;
    let whole = r#"(from r in read_csv("s.csv", Small) select r)"#;
    let update =
        r#"update x in users where x.id == users.key(1) set { x with name: x.name ++ "e" }"#;
    let explain = format!("explain analyze {scan}");
    let export = format!(r#"export {whole} to "out.csv""#);
    let safe = ("verify users", "SafeSnapshot");
    let row = (update, "a concurrent writer of test::users.User");
    let vacuum = ("vacuum users", "the vacuum it asked for");
    let root = dir("pinned-over-a-wait", &[]);
    with_db(&root, |rt, db| {
        let go = Arc::new(AtomicBool::new(false));
        let (held, at) = (go.clone(), rt.clone());
        db.testing().on_step(move |s| {
            while matches!(s, Step::Vacuum(_)) && !held.load(Ordering::SeqCst) {
                sleep(&at, Duration::from_millis(1));
            }
        });
        let put = |name: &str| {
            std::fs::write(root.join("s.csv"), format!("id,name\n1,{name}\n"))
                .expect("the file is written");
            rt.take_in(&root, &|_| true);
        };
        let owner = (db.role_authority().session("owner")).expect("a session");
        for (read, (wait, shown), now) in [
            (&explain, safe),
            (&explain, row),
            (&explain, vacuum),
            // An export runs in no text that writes.
            (&export, safe),
            (&export, vacuum),
        ]
        .into_iter()
        .flat_map(|(read, wait)| ["ann", "bo"].map(|now| (read, wait, now)))
        {
            let what = format!("{read}, {wait}, then {now}");
            put("ann");
            go.store(false, Ordering::SeqCst);
            let mut writer = db.begin(&TxnOptions::default()).expect("it begins");
            in_txn_results(&mut writer, update);
            let text =
                format!("{read}\n{wait}\n{scan}").replace("out.csv", &format!("{wait} {now}.csv"));
            let task = (owner.submit_text(&text, &[], TaskOptions::default()))
                .expect("the text is admitted");
            let waits = |_| {
                let states = query(db, "from c in sys::calls select c.state");
                sleep(rt, Duration::from_millis(1));
                states.iter().any(|s| s.contains(shown))
            };
            assert!((0..1000).any(waits), "{what}: it never waits");
            put(now);
            writer.rollback().expect("the writer rolls back");
            go.store(true, Ordering::SeqCst);
            match finish(rt, &task) {
                Ok(rows) => {
                    assert_eq!("ann", now, "{what}");
                    assert_eq!(Some(r#"Text("ann")"#), rows.last().map(String::as_str));
                }
                Err(e) => {
                    assert_eq!("bo", now, "{what}: {e}");
                    assert_file_changed(&e, "s.csv");
                }
            }
        }
    });
}

#[test]
fn a_temp_relation_belongs_to_its_interactive_transaction() {
    let root = dir("temp-txn", &[]);
    with_db(&root, |_, db| {
        let mut t = db
            .begin(&TxnOptions::default())
            .expect("a transaction begins");
        in_txn_results(&mut t, "temp relation stage : Small key id");
        in_txn_results(&mut t, r#"insert stage { id: 1, name: "ann" }"#);
        assert_eq!(
            strings(&[r#""ann""#]),
            in_txn(&mut t, "from s in stage select s.name"),
            "a later call reads the rows of an earlier one"
        );
        let got = t.query_text(
            "temp relation stage : Small key id",
            &[],
            &TxnCallOptions::default(),
        );
        let invalid = Error::Rejected {
            reason: RejectReason::Invalid {
                detail: "temp relation `stage` is declared twice".to_owned(),
            },
        };
        adtb_testkit::refused_as(got, &invalid, "temp relation `stage` is declared twice");
        t.commit(None).expect("the transaction commits");
        let invalid = Error::Rejected {
            reason: RejectReason::Invalid {
                detail:
                    "`stage` is a parameter of this text, but the call supplies no value for it"
                        .to_owned(),
            },
        };
        adtb_testkit::refused_as(
            Err::<(), _>(failure(db, "(count(s for s in stage))")),
            &invalid,
            "`stage` is a parameter of this text, but the call supplies no value for it",
        );
    });
}

#[test]
fn a_failed_call_keeps_none_of_its_writes_to_temp_relations() {
    let root = dir("temp-failed", &[]);
    with_db(&root, |_, db| {
        let mut t = db
            .begin(&TxnOptions::default())
            .expect("a transaction begins");
        in_txn_results(
            &mut t,
            r#"temp relation stage : Small key id
               insert stage { id: 1, name: "ann" }"#,
        );
        let got = t.query_text(
            r#"insert stage { id: 2, name: "bo" }
                   insert users { id: users.key(1), name: "dup" }"#,
            &[],
            &TxnCallOptions::default(),
        );
        let taken = Error::Rejected {
            reason: RejectReason::KeyViolation {
                relation: "test::users".to_owned(),
                key: "users.key(1)".to_owned(),
            },
        };
        adtb_testkit::refused_as(
            got,
            &taken,
            "`test::users` would hold two rows with key `users.key(1)`",
        );
        assert_eq!(
            strings(&["1"]),
            in_txn(&mut t, "from s in stage select s.id")
        );
    });
}

//! The move of a database of catalog version 8, by the dump the build that held it wrote.

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::Passphrase;
use adtb_testkit::process;

use crate::test_world::open;
use crate::{
    ArchiveTarget, CallOptions, Database, Error, Log, Position, RejectReason, RestorePoint,
    restore_report_in,
};

use super::{COPY, DUMP, Files, no_create, outcome, rows, run};

/// The dump, as the build of catalog version 8 wrote it encrypted under [`PHRASE`]: each entry by a
/// line of its name and its length, then its bytes. A test in that build made it: it opened a
/// database with each longer part of [`LOG`], wrote the rows, grants and bundles the test below
/// reads, and ran `dump to "d"`.
const DUMPED: &[u8] = include_bytes!("older-8.dump");
const PHRASE: &str = "open sesame";
/// The archive of the first rows of its audit, and the digest it exported after, as it wrote them.
const ARCHIVED: &str = include_str!("older-8-audit.txt");
const DIGEST: &str = "0300000000000000010000000000000045f00500000000008d61912a775f267e5752bca8c501a7cbd04467e0771a83742df8895a78075506";

/// The log of the database. The build that ran it admitted `apart`, which this one does not.
const LOG: [&str; 4] = [
    r"module app
add module app
add type P = { z: I64, a: I64 }
add relation ps : P key (z, a)
add type St = Draft | Paid { ref: I64 }
add type T = { id: Key ts, p: Key ps, n: I64, st: St, at: Position }
add relation ts : T key id generate sequence
  index (p, st.Paid.ref)
  unique (n)
add type JobPosition = { title: Text }
add type R = { id: I64, c: Key ps, job: JobPosition }
add relation rs : R key id
",
    r"module app
add constraint apart = from a in rs from b in rs where a.job.title == b.job.title and a.id != b.id select a.id
",
    r"module app
drop constraint apart
add field R.seen: Position fill Position { epoch: 0, lsn: 0 }
add default rs.seen = Position { epoch: 0, lsn: 5 }
grant read ts to web
",
    "module app\ndrop unique (n) in ts\n",
];

/// Returns the files of the dump, each as long as the device it was written to made it.
fn dumped() -> Files {
    let mut files = Files::new();
    let mut rest = DUMPED;
    while !rest.is_empty() {
        let line = rest.iter().position(|&b| b == b'\n').expect("a line");
        let head = std::str::from_utf8(&rest[..line]).expect("a name and a length");
        let (name, len) = head.split_once(' ').expect("a name and a length");
        let end = line + 1 + len.parse::<usize>().expect("a length");
        let mut bytes = rest[line + 1..end].to_vec();
        bytes.resize(bytes.len().next_multiple_of(4096), 0);
        files.insert(format!("{DUMP}/{name}"), bytes);
        rest = &rest[end..];
    }
    files
}

fn restored(rt: &SimRuntime, phrase: Option<&str>) -> Result<usize, Error> {
    let archive = ArchiveTarget::path(DUMP).unwrap();
    let phrase = phrase.map(|p| Passphrase::new(p.to_owned()));
    let latest = RestorePoint::Latest;
    restore_report_in(
        rt.clone(),
        &archive,
        phrase.as_ref(),
        COPY,
        latest,
        &no_create(),
    )
    .map(|report| report.dormant.len())
}

fn asked(db: &Database<SimRuntime>, epoch: u64, lsn: u64, history: u64) -> Result<(), Error> {
    let options = CallOptions {
        after: Some(Position {
            epoch,
            lsn,
            history,
        }),
        ..CallOptions::default()
    };
    db.query_text("count(r for r in rs)", &[], &options)
        .map(drop)
}

/// Contract: a file of catalog version 8 moves whole by its dump. Its rows, a text that looks like a
/// position among them, its migrations and a live bundle that write a position without a history, and
/// the archive of its audit read, each position with history 0. A capability, a setting and a retired
/// bundle stand, the live bundle holds what the log dropped after its pin, and the ledger verifies
/// against a digest exported before the move.
#[test]
fn a_file_of_the_catalog_version_before_histories_moves_whole() {
    let mut sim = Sim::with_files(18, Config::default(), dumped());
    process::run(&mut sim, |rt| {
        assert_eq!(
            Err(Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: "the dump is encrypted: its restore needs a passphrase".to_owned()
                }
            }),
            restored(&rt, None)
        );
        assert_eq!(Ok(0), restored(&rt, Some(PHRASE)));
        let db = open::opened(&rt, COPY, &Log::new(LOG), &no_create());
        let read = |text: &str| rows(&db, text).unwrap().unwrap();
        assert_eq!(
            [
                "{ n: 1, p: ps.key(z: 1, a: 9), at: Position { epoch: 1, lsn: 71, history: 0 } }",
                "{ n: 2, p: ps.key(z: 1, a: 9), at: Position { epoch: 1, lsn: 72, history: 0 } }",
            ],
            *read("from t in ts select { n: t.n, p: t.p, at: t.at }")
        );
        run(
            &db,
            r#"insert rs { id: 4, c: ps.key(z: 2, a: 1), job: JobPosition { title: "new" } }"#,
        )
        .unwrap();
        assert_eq!(
            [
                r#"R { id: 1, c: ps.key(z: 2, a: 1), job: JobPosition { title: "} Position { epoch: 1, lsn: 2 }\" {" }, seen: Position { epoch: 0, lsn: 0, history: 0 } }"#,
                r#"R { id: 2, c: ps.key(z: 1, a: 9), job: JobPosition { title: "cook" }, seen: Position { epoch: 0, lsn: 0, history: 0 } }"#,
                r#"R { id: 3, c: ps.key(z: 1, a: 9), job: JobPosition { title: "late" }, seen: Position { epoch: 0, lsn: 5, history: 0 } }"#,
                r#"R { id: 4, c: ps.key(z: 2, a: 1), job: JobPosition { title: "new" }, seen: Position { epoch: 0, lsn: 5, history: 0 } }"#,
            ],
            *read("rs")
        );
        assert_eq!(
            [r#"{ grantee: "web", privilege: "assert" }"#],
            *read(
                "from g in catalog::grants where g.kind == Deployment select { grantee: g.grantee, privilege: g.privilege }"
            )
        );
        assert_eq!(
            ["4"],
            *read("from s in catalog::settings.RetryLimit select s.retries")
        );
        assert_eq!(
            [
                r#"PendingDrop { object: "app::ts unique (n)", dropped: migrations.key(4), blocking: bundles.key(1) }"#
            ],
            *read("sys::pending_drops")
        );
        assert_eq!(
            Err(RejectReason::Retired {
                bundle: "old-1.0".to_owned()
            }),
            outcome(&db, "old-1.0")
        );
        assert_eq!(Ok(vec!["2".to_owned()]), outcome(&db, "web-1.0"));
        let twice = "insert ts { p: ps.key(z: 2, a: 1), n: 2, st: Draft, at: Position { epoch: 1, lsn: 1 } }";
        let refused = run(&db, twice).map_err(|e| e.to_string());
        assert_eq!(
            Err("constraint `app::ts.unique(n)` is violated by 2 rows".to_owned()),
            refused
        );
        let digest: Vec<u8> = (DIGEST.as_bytes().chunks(2))
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect();
        let found = db.verify_ledger(&digest, &[ARCHIVED]).unwrap().findings;
        assert_eq!(Vec::<String>::new(), found);
        assert_eq!(Vec::<String>::new(), read("verify"));
        assert_eq!(Ok(()), asked(&db, 1, 77, 0));
        let position = |epoch, history| Position {
            epoch,
            lsn: 77,
            history,
        };
        let reason = RejectReason::HistoryForgotten {
            position: position(1, 9),
        };
        assert_eq!(Err(Error::Rejected { reason }), asked(&db, 1, 77, 9));
        let reason = RejectReason::PositionNotOnHistory {
            position: position(2, 0),
        };
        assert_eq!(Err(Error::Rejected { reason }), asked(&db, 2, 77, 0));
        db.close().unwrap();
    });
}

//! The restore of a dump an older build wrote.

use adtb_sim::{Config, Sim};
use adtb_testkit::process;

use crate::test_world::open;
use crate::{CallOptions, Error, Log, Position, RejectReason};

use super::{COPY, DUMP, FILE, dump, no_create, resealed, restore_dump, rows, with_parts};

/// The `audit` entry of a dump the build of catalog version 8 wrote of a database at [`MARKS`], as
/// it wrote it.
const AUDIT_8: &str = include_str!("audit-8.txt");
const MARKS: &str = "module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Mark = { id: Key marks, name: Text, at: Position }
add relation marks : Mark key id generate sequence
";

/// Contract: a dump of catalog version 8, whose positions name no history, restores each with
/// history 0 and leaves alone the text of a string. Its ledger holds the chain to a digest that
/// build exported, whose rows a verify says it cannot hash. A position of a history the file does not list is refused as forgotten.
///
/// The seals and the digest are those the older build wrote. The other entries are of
/// a dump of this build without what version 9 added.
#[test]
fn a_dump_of_the_catalog_version_before_histories_restores_with_history_0() {
    let log = [MARKS.to_owned()];
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new(&log), &open::options(2));
        dump(&db).unwrap();
        db.close().unwrap();
    });
    let files = sim.files();
    let users = format!("{DUMP}/data/app::users.User.arrows");
    let head = AUDIT_8.lines().next().unwrap();
    let marks = r#"Mark { id: marks.key(1), name: "} Position { epoch: 1, lsn: 2 }\" {", at: Position { epoch: 1, lsn: 77 } }"#;
    let marks = format!("{head}\ndata app::marks\n{marks}\n");
    let older = with_parts(
        &files,
        |e| e.catalog_version = 8,
        |name, text| match name {
            "audit" => AUDIT_8.to_owned(),
            "data/app::marks.Mark.txt" => marks.clone(),
            "generators" => {
                let next = |l: &str| match l.starts_with("generator 241 ") {
                    true => "generator 241 257\n".to_owned(),
                    false => format!("{l}\n"),
                };
                text.lines().map(next).collect()
            }
            "ids" => {
                let new = |l: &&str| {
                    !["596", "597"]
                        .iter()
                        .any(|n| l.contains(&format!("id: fields.key({n})")))
                };
                text.lines().filter(new).map(|l| format!("{l}\n")).collect()
            }
            _ => text.to_owned(),
        },
        // Any Arrow stream of other columns than this build reads.
        &[("data/app::marks.Mark.arrows", &files[&users])],
    );
    let older = resealed(&older, |body| {
        let (at, rest) = body.split_once('@').unwrap();
        format!(
            "{at}{}",
            rest.trim_start_matches(|c: char| c.is_ascii_digit())
        )
    });
    let mut sim = Sim::with_files(18, Config::default(), older);
    process::run(&mut sim, |rt| {
        restore_dump(&rt).unwrap();
        let db = open::opened(&rt, COPY, &Log::new(&log), &no_create());
        let read = |text: &str| rows(&db, text).unwrap().unwrap();
        assert_eq!(
            [
                "Position { epoch: 1, lsn: 271544, history: 0 }",
                "Position { epoch: 1, lsn: 287074, history: 0 }",
            ],
            *read("from a in catalog::audit.Commit select a.position")
        );
        assert_eq!(
            [
                r#"{ name: "} Position { epoch: 1, lsn: 2 }\" {", at: Position { epoch: 1, lsn: 77, history: 0 } }"#
            ],
            *read("from m in marks select { name: m.name, at: m.at }")
        );
        let digest = &AUDIT_8[AUDIT_8.find("digest: 0x").unwrap() + 10..][..112];
        let digest: Vec<u8> = (digest.as_bytes().chunks(2))
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect();
        let found = db.verify_ledger(&digest, &[]).unwrap().findings;
        let other = |b: u64| {
            format!(
                "block {b}: its rows are encoded at catalog version 8, and this release encodes \
                 version 9"
            )
        };
        assert_eq!((0..4).map(other).collect::<Vec<_>>(), found);
        let after = |epoch, lsn, history| {
            let position = Position {
                epoch,
                lsn,
                history,
            };
            let options = CallOptions {
                after: Some(position),
                ..CallOptions::default()
            };
            (
                position,
                db.query_text("count(u for u in users)", &[], &options)
                    .map(drop),
            )
        };
        assert_eq!(Ok(()), after(1, 77, 0).1);
        let (position, got) = after(1, 77, 9);
        let reason = RejectReason::HistoryForgotten { position };
        assert_eq!(Err(Error::Rejected { reason }), got);
        let (position, got) = after(2, 77, 0);
        let reason = RejectReason::PositionNotOnHistory { position };
        assert_eq!(Err(Error::Rejected { reason }), got);
    });
}

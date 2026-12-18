//! The log archive of an open database: a segment size off the log block refused, the log recycled
//! only as far as the archive holds it, and a failing archive shown until a pass catches up.

use std::time::Duration;

use crate::runtime::{IoError, OpKind, Runtime};
use crate::test_world::api;
use crate::test_world::open;
use crate::testing::Knobs;
use crate::{CallOptions, CreateOptions, Database, Log, OpenOptions};
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_store::storage::ArchiveStatus;
use adtb_testkit::common;
use adtb_testkit::process;
use adtb_testkit::search::Files;

const DEST: &str = "store";
const SEGMENT: u64 = 1 << 14;

/// Returns the first LSN of each segment in `log_dir`, in order.
fn segments(files: &Files, log_dir: &str) -> Vec<u64> {
    let names = files
        .keys()
        .filter_map(|p| p.strip_prefix(&format!("{log_dir}/")));
    names.map(|n| u64::from_str_radix(n, 16).unwrap()).collect()
}

/// Returns a simulation whose device holds the archive's root.
fn rooted(seed: u64) -> Sim {
    let root = Files::from([(format!("{DEST}/keep"), Vec::new())]);
    Sim::with_files(seed, Config::default(), root)
}

const ROWS: i64 = 8;
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

fn insert<R: Runtime>(db: &Database<R>, ids: std::ops::Range<i64>) {
    for id in ids {
        let name = "x".repeat(4000);
        let text = format!(r#"insert users {{ id: users.key({id}), name: "{name}" }}"#);
        db.query_text(&text, &[], &CallOptions::default())
            .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"));
    }
}

#[test]
fn a_segment_size_off_the_log_block_is_refused() {
    let mut sim = rooted(19);
    let refused = process::run(&mut sim, |rt| {
        let options = OpenOptions {
            create: Some(CreateOptions::default()),
            testing: Knobs::default().with_segment_size(SEGMENT + 1),
            ..open::options(2)
        };
        match Database::open_in(rt, "db.adt", &Log::new([APP]), &options) {
            Err(crate::OpenError::Io(e)) => (e.kind(), e.to_string()),
            other => panic!("not refused as invalid input: {:?}", other.err()),
        }
    });
    let text = format!(
        "segment size {} is not a positive multiple of the log block",
        SEGMENT + 1
    );
    assert_eq!((std::io::ErrorKind::InvalidInput, text), refused);
}

/// Open `db.adt` of `sim` with an archive when `archive`, failing every op `refused` names,
/// insert `rows` and close. Returns the archive's status after the open, or the open's refusal.
fn engine_session(
    sim: &mut Sim,
    archive: bool,
    refused: Match,
    rows: std::ops::Range<i64>,
) -> Result<Option<ArchiveStatus>, crate::OpenError> {
    process::run(sim, |rt| {
        rt.plan(Plan::new().rule(refused, Action::Fail(IoError::Full)));
        let options = OpenOptions {
            log_archive: archive.then(|| DEST.into()),
            create: Some(CreateOptions::default()),
            testing: Knobs::default().with_segment_size(SEGMENT),
            ..open::options(2)
        };
        let db = open::open(&rt, "db.adt", &Log::new([APP]), &options)?;
        let status = db.testing().archive_status();
        insert(&db, rows);
        db.close().unwrap();
        Ok(status)
    })
}

fn none() -> Match {
    Match::kinds([])
}

fn archive_creates() -> Match {
    Match::kind(OpKind::CreateNew).prefixed(DEST)
}

#[test]
fn an_engine_recycles_only_the_segments_its_archive_holds() {
    let mut sim = rooted(20);
    engine_session(&mut sim, true, none(), 0..3 * ROWS).unwrap();
    engine_session(&mut sim, true, archive_creates(), 3 * ROWS..6 * ROWS).unwrap();
    let behind = sim.files();
    let log = "db.adt-log";
    let status = engine_session(&mut sim, true, archive_creates(), 0..0).unwrap();
    let status = status.expect("an archive is set");
    let through = status
        .through
        .expect("the open's pass listed the archive")
        .0;
    let kept = segments(&sim.files(), log);
    assert!(
        through > SEGMENT && *segments(&behind, log).last().unwrap() > through + SEGMENT,
        "the archive holds some of the log, and less than all: {through}"
    );
    assert_eq!(through, kept[0], "{kept:?}");
    let mut unarchived = Sim::with_files(21, Config::default(), behind);
    engine_session(&mut unarchived, false, none(), 0..0).unwrap();
    let first = segments(&unarchived.files(), log)[0];
    assert!(
        first > through,
        "without the archive the recycle removes more: {first}"
    );
}

/// Returns the one row of `sys::archive` of `db`, printed.
fn archive_row(db: &Database<SimRuntime>) -> Vec<String> {
    api::query(
        db,
        "from a in sys::archive select { d: a.destination, a: a.archived, f: a.failure }",
    )
}

/// An archive whose directory cannot be made keeps commits going and holds the whole log;
/// `sys::archive` and `verify` show why until a pass succeeds, and once one does the archive
/// reaches every complete segment.
#[test]
fn a_failing_archive_shows_in_sys_archive_and_verify_until_a_pass_catches_up() {
    let mut sim = rooted(30);
    let (failing, found, lag, caught_up, lag_after) = process::run(&mut sim, |rt| {
        let full = Match::kind(OpKind::CreateDir).prefixed(&format!("{DEST}/"));
        rt.plan(Plan::new().rule(full, Action::Fail(IoError::Full)));
        let options = OpenOptions {
            log_archive: Some(DEST.into()),
            create: Some(CreateOptions::default()),
            testing: Knobs::default().with_segment_size(SEGMENT),
            ..open::options(2)
        };
        let db = Database::open_in(rt.clone(), "db.adt", &Log::new([APP]), &options).unwrap();
        insert(&db, 0..3 * ROWS);
        common::sleep(&rt, &mut rt.io(), Duration::from_secs(2));
        let failing = archive_row(&db);
        let lag = api::query(&db, "from a in sys::archive select a.lag");
        let found: Vec<String> = api::last(&db, "verify")
            .into_iter()
            .filter_map(|row| Some(row.split_once("where: ")?.1.to_owned()))
            .collect();
        rt.plan(Plan::new());
        common::sleep(&rt, &mut rt.io(), Duration::from_secs(2));
        let caught_up = archive_row(&db);
        let lag_after = api::query(&db, "from a in sys::archive select a.lag");
        let files = rt.files();
        db.close().unwrap();
        (failing, found, lag, (caught_up, files), lag_after)
    });
    let (caught_up, files) = caught_up;
    let id = files
        .keys()
        .find_map(|p| p.strip_prefix(&format!("{DEST}/"))?.split_once('/'))
        .map(|(id, _)| id.to_owned())
        .expect("the archive holds the file's directory once it can");
    let why = format!("`{DEST}/{id}`: the device is full");
    let shown = format!("{{ a: None, d: \"{DEST}\", f: Some {{ value: \"{why}\" }} }}");
    assert_eq!(vec![shown], failing);
    let finding = format!("\"the log archive `{DEST}`: {why}\" }}");
    assert_eq!(vec![finding], found);
    let lag: i64 = lag[0].parse().unwrap();
    assert!(
        lag >= 3 * SEGMENT as i64,
        "the whole log is unarchived: {lag}"
    );
    let (epoch, end) = files
        .keys()
        .filter_map(|p| p.strip_prefix(&format!("{DEST}/{id}/"))?.split_once('/'))
        .filter_map(|(epoch, name)| {
            let base = u64::from_str_radix(name.split_once('-')?.0, 16).ok()?;
            Some((u64::from_str_radix(epoch, 16).ok()?, base + SEGMENT))
        })
        .max()
        .expect("a segment is archived once the archive can be written");
    let archived = format!("Some {{ value: Position {{ epoch: {epoch}, lsn: {end} }} }}");
    let shown = format!("{{ a: {archived}, d: \"{DEST}\", f: None }}");
    assert_eq!(vec![shown], caught_up);
    let lag_after: i64 = lag_after[0].parse().unwrap();
    assert!(
        (0..SEGMENT as i64).contains(&lag_after),
        "only the incomplete segment is unarchived: {lag_after}"
    );
}

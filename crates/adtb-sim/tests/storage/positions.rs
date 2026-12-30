//! Which commit positions a file takes and names, by the history each is of.

use std::time::Duration;

use adtb::{CallOptions, Database, Error, Log, Position, RejectReason};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_store::storage::{Lsn, Options, Pager};
use adtb_testkit::process;
use adtb_testkit::profile::assert_reached;
use adtb_testkit::search::Files;

const FILE: &str = "p.adt";
const APP: &str = r"module app
add module app
add type R = { id: Key rs, n: I64 }
add relation rs : R key id generate sequence
";

fn insert(db: &Database<SimRuntime>, n: usize) -> Position {
    let text = format!("insert rs {{ n: {n} }}");
    let done = db.query_text(&text, &[], &CallOptions::default());
    done.expect("the insert runs").commit.expect("it commits")
}

/// Returns how many rows the state at `p` holds.
fn read_at(db: &Database<SimRuntime>, p: Position) -> Result<usize, RejectReason> {
    let Position {
        epoch,
        lsn,
        history,
    } = p;
    let at = format!("Position {{ epoch: {epoch}, lsn: {lsn}, history: {history} }}");
    let text = format!("from r in (at commit {at} {{ rs }}) select r.id");
    match db.query_text(&text, &[], &CallOptions::default()) {
        Ok(mut done) => Ok(api::printed(done.items.remove(0)).len()),
        Err(Error::Rejected { reason }) => Err(reason),
        Err(e) => panic!("{text}: {e:?}"),
    }
}

/// Returns the positions `rows`, printed as `Position` values, hold.
fn positions(rows: &[String]) -> Vec<Position> {
    let number = |row: &str, field: &str| {
        let (_, rest) = row.split_once(field).expect("the field");
        let digits: String = (rest.chars().skip(2))
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().expect("a number")
    };
    (rows.iter())
        .map(|r| Position {
            epoch: number(r, "epoch"),
            lsn: number(r, "lsn"),
            history: number(r, "history"),
        })
        .collect()
}

/// Commit three rows in each of `opens` opens of `files`, closing after each. Returns the positions of
/// the commits.
fn grown(files: &mut Files, seed: u64, opens: usize) -> Vec<Position> {
    let mut sim = Sim::with_files(seed, Config::default(), std::mem::take(files));
    let mut at = Vec::new();
    for _ in 0..opens {
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new([APP]), &open::options(2));
            for n in 0..3 {
                at.push(insert(&db, n));
                adtb_testkit::common::sleep(&rt, Duration::from_millis(20));
            }
            db.close().unwrap();
        });
    }
    *files = sim.files();
    at
}

/// Contract: a read at a commit reads that commit where the history of the file holds it and is refused
/// as off the history where it does not, however late its numbers are; one past the end of the current
/// history is refused as unavailable. Each position the file names, in `sys::commit_times`, in
/// `sys::safe_snapshots` and as the oldest of a refusal, is one a read takes, also while a page that
/// lists its histories does not read. A finding names that page until it reads again, and the file
/// then reads every commit it did.
#[test]
fn a_file_names_only_positions_it_reads_and_judges_one_by_its_history_first() {
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &open::options(2));
        let window = "set setting RetentionWindow = { length: 100h }";
        db.query_text(window, &[], &CallOptions::default()).unwrap();
        db.close().unwrap();
    });
    let mut files = sim.files();
    let kept = grown(&mut files, 2, 2);
    let mut other = files.clone();
    let abandoned = grown(&mut other, 3, 2);
    let own = grown(&mut files, 4, 1);
    let mut lives = 0;
    let mut sim = Sim::with_files(5, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &open::options(2));
        for (i, &p) in kept.iter().chain(&own).enumerate() {
            assert_eq!(Ok(i + 1), read_at(&db, p), "{p}");
        }
        let last = own[own.len() - 1];
        let mut later = 0;
        for &p in &abandoned {
            let off = RejectReason::PositionNotOnHistory { position: p };
            assert_eq!(Err(off), read_at(&db, p), "{p}");
            later += usize::from(p.lsn > last.lsn);
        }
        assert_reached("an abandoned position past the snapshot", later, 1);
        let here = insert(&db, 9);
        let past = Position {
            lsn: here.lsn + 1_000_000,
            ..here
        };
        match read_at(&db, past) {
            Err(RejectReason::HistoryUnavailable { oldest }) => {
                read_at(&db, oldest).unwrap_or_else(|e| panic!("{oldest}: {e:?}"));
            }
            got => panic!("{past}: {got:?}"),
        }
        db.close().unwrap();
        let (pager, _) = Pager::open(rt, &Options::new(FILE)).unwrap();
        lives = pager.lives_page().get();
        pager.close();
    });
    let spoil = |files: &mut Files| {
        files.get_mut(FILE).unwrap()[usize::try_from(lives).unwrap() * 8192 + 100] ^= 1;
    };
    let unread = |db: &Database<SimRuntime>| {
        let found = "from f in sys::verify_findings.Structure select f.where";
        let named = format!("\"page {lives} fails its checksum; it lists the histories");
        let found = api::query(db, found);
        assert!(found.iter().all(|f| f.starts_with(&named)), "{found:?}");
        found.len()
    };
    let mut files = sim.files();
    spoil(&mut files);
    let mut sim = Sim::with_files(6, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &open::options(2));
        insert(&db, 10);
        let forgotten = RejectReason::HistoryForgotten { position: kept[0] };
        assert_eq!(Err(forgotten), read_at(&db, kept[0]));
        let mut named = 0;
        for text in [
            "from c in sys::commit_times select c.position",
            "from s in sys::safe_snapshots select s.position",
        ] {
            for p in positions(&api::query(&db, text)) {
                read_at(&db, p).unwrap_or_else(|e| panic!("{text}: {p}: {e:?}"));
                named += 1;
            }
        }
        assert_reached("positions named once histories are forgotten", named, 2);
        assert_eq!(1, unread(&db));
        db.close().unwrap();
        let (pager, _) = Pager::open(rt, &Options::new(FILE)).unwrap();
        let lost = pager.position(Lsn::from_raw(kept[0].lsn));
        assert_eq!(None, pager.on_history(lost), "{lost:?}");
        pager.close();
    });
    let mut files = sim.files();
    spoil(&mut files);
    let mut sim = Sim::with_files(7, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &open::options(2));
        assert_eq!(0, unread(&db));
        for (i, &p) in kept.iter().chain(&own).enumerate() {
            assert_eq!(Ok(i + 1), read_at(&db, p), "{p}");
        }
        for &position in &abandoned {
            let off = RejectReason::PositionNotOnHistory { position };
            assert_eq!(Err(off), read_at(&db, position), "{position}");
        }
        db.close().unwrap();
    });
}

//! A page the file holds at an LSN past the log's end, met by every entry that reads or writes it.

use std::time::Duration;

use crate::runtime::Runtime;
use crate::test_world::api;
use crate::test_world::open;
use crate::testing::Knobs;
use crate::{
    ArchiveTarget, CallOptions, Database, Error, FatalReason, Log, OpenOptions, RestorePoint,
    restore_in,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::{self, HEADER_LEN, Lsn, Options, Pager, Pid};
use adtb_testkit::common;
use adtb_testkit::damage::DataFile;
use adtb_testkit::process;

use adtb_testkit::damage::Files;

const SEED: u64 = 61;
const FILE: &str = "past_end.adt";
const RESTORED: &str = "restored.adt";
const PAGE: usize = 8192;
const PAST: u64 = 1 << 40;
const GOOGLE: &str = "app::identities.Google";
const APP: &str = r"module app
add module app
add type Identity { id: Key identities, tag: Text }
  = Google { gid: Text }
  | Apple  { sub: Text }
add relation identities : Identity key id generate sequence
  index (tag)
";

/// What an entry answered.
#[derive(Debug, PartialEq)]
enum Met {
    Refused(String),
    Found(Vec<String>),
    Copied(Vec<u64>),
    Finished,
    Other(String),
}

type Enter = fn(&Database<SimRuntime>, &SimRuntime) -> Met;

fn options() -> OpenOptions {
    OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..open::options(2)
    }
}

/// Returns a closed file whose one page of `identities.Google` carries LSN `PAST`, and that page.
fn planted() -> (Files, Pid) {
    let (mut files, page) = built();
    stamp(&mut files, page, PAST);
    (files, page)
}

/// Returns a closed file holding every `identities.Google` row on one page, and that page.
fn built() -> (Files, Pid) {
    let mut sim = Sim::new(SEED, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        for i in 1..=3 {
            api::results(
                &db,
                &format!(
                    r#"insert identities.Google {{ id: identities.key({i}), tag: "t{i}", gid: "g{i}" }}
                       insert identities.Apple {{ id: identities.key({}), tag: "u{i}", sub: "s{i}" }}"#,
                    i + 10
                ),
            );
        }
        let t = db.testing();
        let pages = t
            .pages(t.heap("app::identities", "Google").unwrap())
            .unwrap();
        assert_eq!(1, pages.len(), "one page holds every Google row");
        db.close().unwrap();
        pages[0]
    });
    (sim.files(), page)
}

/// Set the LSN of `page` in `files` to `lsn`, sealed.
fn stamp(files: &mut Files, page: Pid, lsn: u64) {
    let bytes = DataFile::new(FILE, PAGE).page_mut(files, page);
    bytes[..8].copy_from_slice(&lsn.to_le_bytes());
    storage::seal(page, bytes);
}

/// Returns the end of the log the next open of `files` recovers.
fn recovered_end(files: &Files) -> Lsn {
    let mut sim = Sim::with_files(SEED, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let (pager, opening) = Pager::open(rt, &Options::new(FILE)).unwrap();
        let recovery = opening.recovery().cloned().expect("the open recovered");
        pager.close();
        recovery.end
    })
}

fn answered(got: Result<Vec<crate::DynRows>, Error>) -> Met {
    match got {
        Err(Error::Fatal {
            reason: FatalReason::Quarantined { what },
        }) => Met::Refused(what),
        Ok(_) => Met::Other("ran".to_owned()),
        Err(e) => Met::Other(format!("{e:?}")),
    }
}

fn text(db: &Database<SimRuntime>, text: &str) -> Met {
    answered(
        db.query_text(text, &[], &CallOptions::default())
            .map(|r| r.items),
    )
}

fn verify(db: &Database<SimRuntime>, relation: Option<&str>) -> Met {
    let found = db.verify(relation).map(api::printed);
    found.map_or_else(|e| Met::Other(format!("{e:?}")), Met::Found)
}

fn scrub(db: &Database<SimRuntime>, rt: &SimRuntime) -> Met {
    let every = "Some { value: 1h }";
    api::results(
        db,
        &format!("set setting ScrubInterval = {{ every: {every} }}"),
    );
    common::sleep(rt, &mut rt.io(), Duration::from_secs(3600 + 60));
    let found = api::sorted(api::result(db, "from f in sys::verify_findings select f"));
    let t = db.testing();
    let heap = t
        .own_mark(t.heap("app::identities", "Google").unwrap())
        .unwrap();
    let named = format!("where: \"{GOOGLE} is quarantined\" }}");
    let (marks, rest): (Vec<String>, Vec<String>) = found
        .into_iter()
        .partition(|r| r.starts_with("Structure {") && r.ends_with(&named));
    if marks.len() != usize::from(t.probe().marked(heap)) {
        return Met::Other(format!("the rows naming the mark: {marks:?}"));
    }
    Met::Found(rest)
}

fn job(db: &Database<SimRuntime>, rt: &SimRuntime, start: &str) -> Met {
    if let Err(e) = db.query_text(start, &[], &CallOptions::default()) {
        return answered(Err(e));
    }
    for _ in 0..600 {
        if api::printed(api::result(db, "from j in sys::jobs select j.id")).is_empty() {
            return Met::Finished;
        }
        common::sleep(rt, &mut rt.io(), Duration::from_millis(100));
    }
    let jobs = api::printed(api::result(db, "from j in sys::jobs select j"));
    Met::Other(format!("the job never finished: {jobs:?}"))
}

fn backup(db: &Database<SimRuntime>, rt: &SimRuntime) -> Met {
    api::results(db, "backup to \"bk\"");
    let archive = ArchiveTarget::path("bk").unwrap();
    let options = OpenOptions {
        create: None,
        ..open::options(2)
    };
    let latest = RestorePoint::Latest;
    let restored = restore_in(rt.clone(), &archive, "copy.adt", latest, &options);
    restored.map_or_else(|e| Met::Other(format!("{e:?}")), Met::Copied)
}

#[rustfmt::skip]
const ENTRIES: [(&str, Enter); 12] = [
    ("query", |db, _| text(db, "from i in identities.Google select i.gid")),
    ("insert", |db, _| text(db, r#"insert identities.Google { id: identities.key(9), tag: "t9", gid: "g9" }"#)),
    ("update", |db, _| text(db, r#"update i in identities.Google where key i == identities.key(1) set Google { i with gid: "h" }"#)),
    ("delete", |db, _| text(db, "delete i in identities where key i == identities.key(1)")),
    ("retag", |db, _| text(db, r#"update i in identities.Google where key i == identities.key(1) set Apple { i with sub: "r" }"#)),
    ("vacuum", |db, _| text(db, "vacuum identities")),
    ("reindex", |db, rt| job(db, rt, "reindex identities")),
    ("dump", |db, _| text(db, "dump to \"d\"")),
    ("verify", |db, _| verify(db, None)),
    ("verify identities", |db, _| verify(db, Some("identities"))),
    ("scrub", scrub),
    ("backup", backup),
];

/// Returns `rows`, printed findings, without the time each was found.
fn unclocked(rows: &[String]) -> Vec<String> {
    let cut = |r: &String| match (r.find(", at: "), r.find(", where: ")) {
        (Some(at), Some(place)) => format!("{}{}", &r[..at], &r[place..]),
        _ => r.clone(),
    };
    rows.iter().map(cut).collect()
}

/// Returns what verify and scrub find of `page` at `PAST` in a file whose log recovery ends at
/// `end`.
fn stale_reported(page: Pid, end: Lsn) -> Vec<String> {
    let (p, end) = (page.get(), end.get());
    vec![
        format!(
            "StalePage {{ id: verify_findings.key(1), run: RunId(1), where: \"page {p} is stale: \
             it holds LSN {PAST}, not the {end} the log expects\" }}"
        ),
        format!(
            "Structure {{ id: verify_findings.key(2), run: RunId(1), where: \"page {p} holds \
             LSN {PAST}, which no record the log retains past LSN {end} wrote\" }}"
        ),
    ]
}

/// Returns what verify and scrub find of `page` failing its checksum.
fn checksum_reported(page: Pid) -> Vec<String> {
    let p = page.get();
    vec![format!(
        "Checksum {{ id: verify_findings.key(1), run: RunId(1), where: \"page {p} fails its checksum\" }}"
    )]
}

/// Returns why `met` is not what the spec states for `entry` meeting page `page`.
fn wrong(entry: &str, page: Pid, met: &Met, reported: &[String]) -> Option<String> {
    let right = match met {
        Met::Refused(what) => {
            !matches!(entry, "verify" | "verify identities" | "scrub" | "backup") && what == GOOGLE
        }
        Met::Found(rows) => {
            matches!(entry, "verify" | "verify identities" | "scrub") && unclocked(rows) == reported
        }
        Met::Copied(damaged) => entry == "backup" && *damaged == [page.get()],
        Met::Finished => entry == "reindex",
        Met::Other(_) => false,
    };
    (!right).then(|| format!("{entry}: {met:?}"))
}

/// Returns how each entry, run on the file `name` of `files`, departs from the spec for its
/// damaged page `page`.
fn sweep(files: &Files, name: &str, page: Pid, reported: &[String]) -> Vec<String> {
    let bytes = DataFile::new(name, PAGE).page(files, page).to_vec();
    let mut defects = Vec::new();
    for (entry, enter) in ENTRIES {
        let mut sim = Sim::with_files(SEED, Config::default(), files.clone());
        let marked = process::run(&mut sim, |rt| {
            let db = open::opened(&rt, name, &Log::new([APP]), &options());
            defects.extend(wrong(entry, page, &enter(&db, &rt), reported));
            let t = db.testing();
            let heap = t
                .own_mark(t.heap("app::identities", "Google").unwrap())
                .unwrap();
            let marked = t.probe().marked(heap);
            if let Err(e) = db.close()
                && !matches!(
                    e,
                    Error::Fatal {
                        reason: FatalReason::Quarantined { .. }
                    }
                )
            {
                defects.push(format!("{entry}: close: {e:?}"));
            }
            marked
        });
        if !marked && entry != "backup" {
            defects.push(format!("{entry}: {GOOGLE} is not quarantined"));
        }
        if DataFile::new(name, PAGE).page(&sim.files(), page) != bytes {
            defects.push(format!("{entry}: the page changed"));
        }
    }
    defects
}

#[test]
fn every_entry_refuses_or_reports_a_page_past_the_log_end_and_leaves_it_unchanged() {
    let (files, page) = planted();
    let reported = stale_reported(page, recovered_end(&files));
    assert_eq!(Vec::<String>::new(), sweep(&files, FILE, page, &reported));
}

/// Returns a file whose page of `identities.Google` `damage` changed, given the end of the log its
/// next open recovers, backed up once the log passes that end and restored as `RESTORED`, and the
/// page.
fn restored(damage: fn(&mut Files, Pid, Lsn)) -> (Files, Pid) {
    let (mut files, page) = built();
    let end = recovered_end(&files);
    damage(&mut files, page, end);
    let mut sim = Sim::with_files(SEED, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        for i in 21..=23 {
            let apple = format!(
                r#"insert identities.Apple {{ id: identities.key({i}), tag: "v{i}", sub: "s{i}" }}"#
            );
            api::results(&db, &apple);
        }
        let t = db.testing();
        let heap = t
            .own_mark(t.heap("app::identities", "Google").unwrap())
            .unwrap();
        assert!(!t.probe().marked(heap));
        api::results(&db, "backup to \"bk0\"");
        let (manifest, _) = storage::read_manifest(&rt, "bk0").unwrap();
        assert_eq!(vec![page], manifest.damaged);
        assert!(
            manifest.quarantined.is_empty(),
            "{:?}",
            manifest.quarantined
        );
        assert!(manifest.end.lsn > end, "{:?} {end:?}", manifest.end);
        db.close().unwrap();
        let archive = ArchiveTarget::path("bk0").unwrap();
        let options = OpenOptions {
            create: None,
            ..open::options(2)
        };
        let got = restore_in(rt, &archive, RESTORED, RestorePoint::Latest, &options);
        assert_eq!(vec![page.get()], got.unwrap());
    });
    (sim.files(), page)
}

#[test]
fn a_page_a_backup_copied_past_the_log_end_stays_refused_in_the_restored_file() {
    let (files, page) = restored(|files, page, end| stamp(files, page, end.get()));
    let reported = checksum_reported(page);
    assert_eq!(
        Vec::<String>::new(),
        sweep(&files, RESTORED, page, &reported)
    );
}

#[test]
fn a_page_a_backup_copied_rotted_stays_refused_in_the_restored_file() {
    let (files, page) = restored(|files, page, _| {
        DataFile::new(FILE, PAGE).flip(files, page, 200 - HEADER_LEN);
    });
    let reported = checksum_reported(page);
    assert_eq!(
        Vec::<String>::new(),
        sweep(&files, RESTORED, page, &reported)
    );
}

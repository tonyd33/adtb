//! Every command at the smallest query memory an open accepts and at sizes around what a command
//! needs, each budget with room for one grant, in process and through a server.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::runtime::{Clock, Threads};
use adtb::{
    CallOptions, Error, Limit, Log, OpenError, OpenOptions, QueryMemory, Registration,
    RejectReason, version_hash,
};
use adtb_lang::ast::{AdhocItem, Command};
use adtb_lang::evolve::Source;
use adtb_lang::parse::{Options as ParseOptions, parse_adhoc, parse_migration};
use adtb_sim::SimRuntime;
use adtb_simkit::api::task;
use adtb_simkit::open::{self, options};
use adtb_testkit::process::once;
use adtb_testkit::profile;
use adtb_testkit::scratch::Scratch;

use adtb_testkit::common::sleep;

const SCHEMA: &str = "module shop
add module shop
add type Item = { id: Key items, name: Text }
add relation items : Item key id generate sequence
  index (name)
";

/// The largest query memory tried, in which every command that runs completes.
const MOST: u64 = 4 << 20;

/// How long a command may take.
const SOON: Duration = Duration::from_secs(60);

/// A text of each command, in an order each finds what the ones before it left.
const TEXTS: &[&str] = &[
    "explain from i in shop::items select i.name",
    "explain analyze insert shop::items { name: \"n\" }",
    "explain web-1.0::names()",
    "vacuum shop::items",
    "verify",
    "verify shop::items",
    "set setting StatementLimit = { limit: Some { value: 9s } }",
    "set setting DefaultLease = { lease: 9d }",
    "reindex shop::items",
    "cancel call sys::calls.key(987654)",
    "terminate session sys::sessions.key(987654)",
    "print schema",
    "export (from i in shop::items select { id: i.id, name: i.name }) to \"DIR/NEW.csv\"",
    "dump to \"NEW-dump\"",
    "backup to \"NEW-backup\"",
    "restore from \"NEW-dump\" to \"NEW-restored\"",
    "ledger digest",
    "archive audit through 3 to \"DIR/NEW-audit\"",
    "finalize upgrade",
    "register bundle \"DIR/web-1.1.adb\"",
    "supersede bundle web-1.0 by web-1.1",
    "retire bundle web-1.0",
    "apply migrations \"none.adt\"",
    "compact into \"NEW-compact.adt\"",
];

/// Commands refused otherwise where the one they build on was refused.
const NEEDS: [(&str, &str); 3] = [
    ("restore", "dump"),
    ("archive", "ledger"),
    ("supersede", "register"),
];

/// Returns the command `text` is, `None` for one the engine does not run.
fn command(text: &str) -> Option<&'static str> {
    let items = parse_adhoc(text, ParseOptions::default()).ok().expect(text);
    let [AdhocItem::Command(c, _)] = &items[..] else {
        panic!("{text} is no command");
    };
    named(c)
}

fn named(c: &Command) -> Option<&'static str> {
    Some(match c {
        Command::Explain { .. } => "explain",
        Command::CancelCall(_) => "cancel call",
        Command::TerminateSession(_) => "terminate session",
        Command::Vacuum(_) => "vacuum",
        Command::Verify(_) => "verify",
        Command::Reindex { .. } => "reindex",
        Command::Compact(_) => "compact",
        Command::FinalizeUpgrade => "finalize upgrade",
        Command::RetireBundle(_) => "retire bundle",
        Command::SupersedeBundle(..) => "supersede bundle",
        Command::SetSetting(..) => "set setting",
        Command::Export { .. } => "export",
        Command::RegisterBundle(_) => "register bundle",
        Command::ApplyMigrations(_) => "apply migrations",
        Command::PrintSchema => "print schema",
        Command::ArchiveAudit { .. } => "archive audit",
        Command::LedgerDigest => "ledger digest",
        Command::Dump { .. } => "dump",
        Command::Restore { .. } => "restore",
        Command::Backup { .. } => "backup",
        Command::PinPlan(_)
        | Command::UnpinPlan(_)
        | Command::RotateKek(_)
        | Command::RotateDek
        | Command::DestroyDek(_) => return None,
    })
}

const COMMANDS: usize = 20;

/// Returns whether the command `text` is refused at any memory, `served` through a server.
fn refused_always(text: &str, served: bool) -> bool {
    let in_process = ["compact", "restore"].iter().any(|c| text.starts_with(c));
    text.starts_with("apply") || served && in_process
}

fn bundle(name: &str) -> String {
    let file = parse_migration(SCHEMA, ParseOptions::default())
        .ok()
        .expect("the migration parses");
    let source = Source::default()
        .migrate(&file, SCHEMA)
        .expect("the migration applies");
    let hash = version_hash(&source).expect("the log resolves");
    let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "bundle {name} pins 1 ({hash}) edition \"2026-10\" lease 8d\nimport shop\n\
         query names () -> Set Text = from i in items select i.name\n"
    )
}

/// Run `body` on a thread of its own. Returns what it returned, `None` when that took longer
/// than [`SOON`].
fn within<T: Send + 'static>(
    rt: &SimRuntime,
    body: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let got = Arc::new(Mutex::new(None));
    let out = got.clone();
    rt.spawn("command", move || {
        let done = body();
        *out.lock().expect("unpoisoned") = Some(done);
    });
    let until = rt.now() + SOON;
    loop {
        let taken = got.lock().expect("unpoisoned").take();
        if let Some(done) = taken {
            return Some(done);
        }
        if rt.now() >= until {
            return None;
        }
        sleep(rt, Duration::from_millis(1));
    }
}

/// What a command did at a size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Got {
    Done,
    /// Refused with the statement limit, naming the memory of its grant.
    Memory,
    /// Refused as a command of its kind is whatever the memory, or for what it needs.
    Refused,
}

fn got(case: &str, size: u64, refusable: bool, r: Result<(), Error>) -> Got {
    match r {
        Ok(()) => Got::Done,
        Err(Error::Rejected {
            reason: RejectReason::StatementLimit { limit },
        }) => {
            assert_eq!(Limit::Memory { bytes: size as i64 }, limit, "{case}");
            Got::Memory
        }
        Err(_) if refusable => Got::Refused,
        Err(e) => panic!("{case}: {e:?}"),
    }
}

/// What each of [`TEXTS`] did.
type Ran = BTreeMap<&'static str, Got>;

/// Run each of [`TEXTS`] at a budget and per-query bound of the first of `sizes` an open accepts,
/// each open it refuses naming that memory, `served` through a server, on a database that serves
/// the bundle web-1.0 when `bundled`. Returns that size and what each did.
fn ran(sizes: &[u64], served: bool, bundled: bool) -> (u64, Ran) {
    let dir = Scratch::new(
        "command-memory",
        &format!("{}-{served}-{bundled}", sizes[0]),
    );
    std::fs::write(dir.join("web-1.1.adb"), bundle("web-1.1")).expect("the bundle is written");
    once(sizes[0] ^ u64::from(served), |rt| {
        rt.take_in(&dir, &|_| true);
        let opts = OpenOptions {
            file_roots: vec![dir.to_path_buf()],
            export_roots: vec![dir.to_path_buf(), ".".into()],
            ..options(2)
        };
        let log = Log::new([SCHEMA]);
        let db = open::opened(&rt, "memory.adt", &log, &opts);
        let authority = db.role_authority();
        let owner = authority.session("owner").expect("the owner");
        if bundled {
            let web = Registration::bundle(bundle("web-1.0")).expect("the bundle parses");
            authority.register(&owner, &web).expect("it registers");
        }
        db.query_text(
            "insert shop::items { name: \"a\" }",
            &[],
            &CallOptions::default(),
        )
        .expect("the insert commits");
        db.close().expect("it closes");
        let opened = sizes.iter().find_map(|&size| {
            let small = OpenOptions {
                query_memory: QueryMemory::default()
                    .with_budget(Some(size))
                    .with_per_query(Some(size)),
                ..opts.clone()
            };
            match open::open(&rt, "memory.adt", &log, &small) {
                Ok(db) => Some((size, db)),
                Err(OpenError::RegistrationRefused { reason, .. }) => {
                    assert_eq!(Got::Memory, got("the open", size, false, Err(reason)));
                    None
                }
                Err(e) => panic!("the open at {size} bytes: {e:?}"),
            }
        });
        let (size, db) = opened.expect("a size opens");
        sleep(&rt, Duration::from_millis(1100));
        let mut out = BTreeMap::new();
        for text in TEXTS {
            let case = format!("{size} bytes, served {served}: {text}");
            let new = format!("{size}-{served}");
            let run = (text.replace("NEW", &new)).replace("DIR", &dir.display().to_string());
            let (db, rt2) = (db.clone(), rt.clone());
            let r = within(&rt, move || -> Result<(), Error> {
                if served {
                    let owner = db.role_authority().session("owner")?;
                    return task(&rt2, &owner, &run);
                }
                db.query_text(&run, &[], &CallOptions::default()).map(drop)
            });
            let r = r.unwrap_or_else(|| panic!("{case}: not done after {SOON:?}"));
            let lacks = NEEDS.iter().any(|(c, needed)| {
                let done = |t: &&str| t.starts_with(needed) && out.get(*t) == Some(&Got::Done);
                text.starts_with(c) && !TEXTS.iter().any(done)
            });
            let lacks = lacks || !bundled && text.contains("web-1.0");
            let refusable = lacks || refused_always(text, served);
            out.insert(*text, got(&case, size, refusable, r));
        }
        (size, out)
    })
}

#[test]
fn every_command_ends_from_the_smallest_query_memory_an_open_accepts() {
    let named: BTreeSet<&str> = TEXTS.iter().filter_map(|t| command(t)).collect();
    assert_eq!(COMMANDS, named.len(), "{named:?}");
    for served in [false, true] {
        let (_, least) = ran(&[0], served, false);
        let refused = least.values().filter(|g| **g == Got::Memory).count();
        assert!(refused >= 5, "served {served}: {least:?}");
        let sizes: Vec<u64> = (0..).map(|n| 1 << n).take_while(|s| *s < MOST).collect();
        let (least, _) = ran(&sizes, served, true);
        if profile::every_case() {
            for size in sizes.into_iter().filter(|s| *s > least) {
                ran(&[size], served, true);
            }
        }
        let (_, most) = ran(&[MOST], served, true);
        for (text, got) in most {
            let want = match refused_always(text, served) {
                true => Got::Refused,
                false => Got::Done,
            };
            assert_eq!(want, got, "served {served}: {text}");
        }
    }
}

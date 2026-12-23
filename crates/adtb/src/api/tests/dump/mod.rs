//! Logical dumps of a database and their restores into new files: the round trip, the refusals,
//! and dump and restore under a failed op or a crash.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use crate::catalog::{Catalog, Dormant, version_hash};
use crate::exec::Val;
use crate::key::Value;
use crate::runtime::{IoError, Op, OpKind, Runtime as _};
use crate::test_world::api;
use crate::test_world::grants;
use crate::test_world::open;
use crate::{
    ArchiveTarget, CallOptions, Called, Capability, Database, Error, FatalReason, Log, OpenOptions,
    Position, Registration, RejectReason, RestorePoint, TxnOptions, restore_in, restore_report_in,
};
use adtb_lang::evolve::{Privilege, Source};
use adtb_lang::parse::{Options, parse_migration};
use adtb_lang::types::{Base, Ty};
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime, Struck};
use adtb_store::storage::{self, Envelope, Lsn, Pager, Passphrase};
use adtb_testkit::corpus;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, every_case, spread};
use adtb_testkit::search::{self, Files};

mod edits;

use edits::{Restore, restored_as};

const FILE: &str = "app.adt";
const DUMP: &str = "d";
const COPY: &str = "copy.adt";
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Shape { name: Text } = Circle { r: I64 } | Square { side: I64 }
add relation shapes : Shape key name
";
const ROWS: &str = r#"transact
  insert users { name: "ann" }
  insert users { name: "bo" }
  insert users { name: "cy" }
  insert shapes.Circle { name: "c", r: 2 }
  insert shapes.Square { name: "s", side: 3 }"#;
const LATER: &str = "module app\nadd constructor Shape.Dot { at: I64 }\ndeprecate shapes.Square\n";

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

fn app_log() -> Vec<String> {
    vec![APP.to_owned(), LATER.to_owned()]
}

fn run<R: crate::runtime::Runtime>(db: &Database<R>, text: &str) -> Result<(), Error> {
    db.query_text(text, &[], &CallOptions::default()).map(drop)
}

/// Returns what `text` answers on `db`: its rows printed and sorted, or its error.
fn answer(db: &Database<SimRuntime>, text: &str) -> String {
    match rows(db, text) {
        Ok(Some(rows)) => rows.join("\n"),
        Ok(None) => "no result".to_owned(),
        Err(e) => format!("error {e:?}"),
    }
}

/// Returns the rows of the last result `text` answers on `db`, printed and sorted.
fn rows(db: &Database<SimRuntime>, text: &str) -> Result<Option<Vec<String>>, Error> {
    let mut results = db.query_text(text, &[], &CallOptions::default())?;
    Ok(results.items.pop().map(|rows| {
        let form = rows.form().clone();
        let mut out: Vec<String> = rows
            .map(|r| adtb_lang::textual::print(&r.unwrap(), &form).unwrap())
            .collect();
        out.sort();
        out
    }))
}

/// Returns the texts reading every stored relation of `db`, the catalog's included.
/// The catalog relations the log alone fills, which a restore of the log reproduces.
const LOGGED: [&str; 14] = [
    "types",
    "constructors",
    "ctor_states",
    "value_states",
    "fields",
    "relations",
    "named_sets",
    "set_members",
    "indexes",
    "index_ctors",
    "constraints",
    "functions",
    "defaults",
    "computed",
];

/// The catalog relations of deployment state a dump carries.
const DEPLOYED: [&str; 10] = [
    "bundles",
    "registered",
    "feeds",
    "feed_members",
    "roles",
    "credentials",
    "grants",
    "peer_mappings",
    "settings",
    "audit",
];

/// Returns the texts reading every relation of a user module of `db`, of [`LOGGED`] and of
/// [`DEPLOYED`].
fn every_relation(db: &Database<SimRuntime>) -> Vec<String> {
    let s = db.schema();
    let user = s
        .relations
        .iter()
        .filter(|r| !r.volatile && !s.module(r.module).engine);
    let user = user.map(|r| format!("{}::{}", s.module(r.module).name, r.name));
    let catalog = LOGGED.iter().chain(&DEPLOYED);
    user.chain(catalog.map(|r| format!("catalog::{r}")))
        .collect()
}

fn dump<R: crate::runtime::Runtime>(db: &Database<R>) -> Result<(), Error> {
    run(db, &format!("dump to \"{DUMP}\""))
}

fn restore(rt: &SimRuntime, to: RestorePoint, options: &OpenOptions) -> Result<(), Error> {
    let archive = ArchiveTarget::path(DUMP).unwrap();
    restore_in(rt.clone(), &archive, COPY, to, options).map(drop)
}

/// Give `FILE` roles `web` and `gone`, a credential and a peer mapping of `web`, a capability
/// granted to it, a setting and their audit rows, then drop `gone`.
fn deploy(rt: &SimRuntime) {
    let db = open::opened(rt, FILE, &Log::new(&[APP.to_owned()]), &open::options(2));
    let authority = db.role_authority();
    for role in ["web", "gone"] {
        authority.create_role(role).unwrap();
    }
    authority
        .grant_capability("web", Capability::Assert, false)
        .unwrap();
    authority.drop_role("gone").unwrap();
    run(&db, "set setting RetryLimit = { retries: 4 }").unwrap();
    db.close().unwrap();
    let credential = vec![
        ("id", Value::I64(1)),
        ("role", Value::I64(2)),
        ("salt", Value::Bytes(b"salt".to_vec())),
        ("iterations", Value::I32(4096)),
        ("stored_key", Value::Bytes(vec![7; 32])),
        ("server_key", Value::Bytes(vec![9; 32])),
    ];
    let mapping = vec![
        ("listener", Value::Text("local".to_owned())),
        ("ordinal", Value::I32(1)),
        ("pattern", Value::Text("svc".to_owned())),
        ("role", Value::Text("web".to_owned())),
    ];
    write_rows(
        rt,
        vec![
            ("credentials", "Credential", credential),
            ("peer_mappings", "PeerMapping", mapping),
        ],
    );
}

/// A catalog relation, one of its constructors and the fields of a row of it.
type CatalogRow = (&'static str, &'static str, Vec<(&'static str, Value)>);

/// Write `rows` into the catalog of the closed `FILE`.
fn write_rows(rt: &SimRuntime, rows: Vec<CatalogRow>) {
    let options = storage::Options {
        page_size: 8192,
        ..storage::Options::new(FILE)
    };
    let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
    let (catalog, txns) = Catalog::open(rt.clone(), &pager).unwrap();
    for (relation, ctor, fields) in rows {
        grants::deploy_fields(&catalog, &pager, &txns, (relation, ctor), fields);
    }
    drop((catalog, txns));
    pager.close();
}

const HELLO: &str = "query hello () -> Text = \"hi\"\n";
const READS: &str = "import app\nquery names () -> Set Text = from u in users select u.name\n";

/// Returns bundle `name` pinned at the last version of [`app_log`], with `clauses`, holding
/// `body`.
pub(in crate::api) fn bundle(name: &str, clauses: &str, body: &str) -> Registration {
    let mut source = Source::default();
    for text in app_log() {
        let file = parse_migration(&text, Options::default()).ok().unwrap();
        source = source.migrate(&file, &text).unwrap();
    }
    let hash = version_hash(&source).expect("the log resolves");
    let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let pins = format!("pins 2 ({hash}) edition \"2026-10\"");
    Registration::bundle(format!("bundle {name} {pins}{clauses}\n{body}")).unwrap()
}

/// The bundles of [`dumped`], each with the outcome of calling its first query.
fn bundle_outcomes() -> [(&'static str, Result<Vec<String>, RejectReason>); 6] {
    let names = Ok(vec!["\"ann\"".to_owned(), "\"bo\"".to_owned()]);
    [
        (
            "app-0.9",
            Err(RejectReason::BundleSuperseded {
                bundle: "app-0.9".into(),
            }),
        ),
        ("app-1.0", names),
        (
            "gui-1.0",
            Err(RejectReason::BundleSuperseded {
                bundle: "gui-1.0".into(),
            }),
        ),
        (
            "old-1.0",
            Err(RejectReason::Retired {
                bundle: "old-1.0".into(),
            }),
        ),
        (
            "short-1.0",
            Err(RejectReason::BundleExpired {
                bundle: "short-1.0".into(),
                query: String::new(),
            }),
        ),
        ("tool-1.0", Ok(vec!["\"hi\"".to_owned()])),
    ]
}

/// Register the bundles of [`bundle_outcomes`] on `db`, `tool-1.0` as `web`, the owner of its
/// family, then supersede `app-0.9`, retire `old-1.0` and latch the lease of `short-1.0` as
/// expired. Returns a feed of `app-1.0` over `app::users` and its member row.
fn register_bundles(rt: &SimRuntime, db: &Database<SimRuntime>) -> Vec<CatalogRow> {
    let authority = db.role_authority();
    for (name, _) in bundle_outcomes() {
        let (role, clauses, body) = match name {
            "tool-1.0" => ("web", "", HELLO),
            "gui-1.0" => continue,
            "short-1.0" => ("owner", " lease 1h", READS),
            _ => ("owner", "", READS),
        };
        let session = authority.session(role).unwrap();
        authority
            .register(&session, &bundle(name, clauses, body))
            .unwrap();
    }
    run(db, "supersede bundle app-0.9 by app-1.0").unwrap();
    run(db, "retire bundle old-1.0").unwrap();
    adtb_testkit::common::sleep(rt, &mut rt.io(), Duration::from_secs(3 * 3600));
    run(db, "set setting LeaseGrace = { grace: 2h }").unwrap();
    let key = |text: &str| {
        let key = answer(db, text);
        let digits = key.trim_end_matches(')').rsplit('(').next().unwrap();
        Value::I64(digits.parse().unwrap())
    };
    let relation = key("from r in catalog::relations where r.name == \"users\" select r.id");
    let ctor = key("from c in catalog::constructors where c.name == \"User\" select c.id");
    let feed = vec![
        ("id", Value::I64(1)),
        ("bundle", Value::I64(2)),
        ("name", Value::Text("users".to_owned())),
        ("ordinal", Value::I32(1)),
        ("relation", relation.clone()),
        ("set", Value::Text("app::users".to_owned())),
    ];
    let member = vec![
        ("feed", Value::I64(1)),
        ("relation", relation),
        ("ctor", ctor),
    ];
    vec![
        ("feeds", "Feed", feed),
        ("feed_members", "FeedMember", member),
    ]
}

/// Returns a device holding `FILE` with `ROWS`, the deployment state of [`deploy`], the bundles
/// of [`register_bundles`], the third user deleted, and its dump, and the position the dump's snapshot reads.
fn dumped() -> (Files, Position) {
    let mut sim = Sim::new(1, Config::default());
    let at = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new(&[APP.to_owned()]), &open::options(2));
        run(&db, ROWS).unwrap();
        db.close().unwrap();
        deploy(&rt);
        let db = open::opened(&rt, FILE, &Log::new(app_log()), &open::options(2));
        let feed = register_bundles(&rt, &db);
        db.close().unwrap();
        write_rows(&rt, feed);
        let gui = OpenOptions {
            registrations: vec![bundle("gui-1.0", "", HELLO)],
            ..open::options(2)
        };
        let db = open::open(&rt, FILE, &Log::new(app_log()), &gui).unwrap();
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &Log::new(app_log()), &open::options(2));
        run(&db, "delete u in users where u.name == \"cy\"").unwrap();
        let t = db.begin(&TxnOptions::default()).unwrap();
        let at = t.commit(None).unwrap();
        dump(&db).unwrap();
        db.close().unwrap();
        at
    });
    (sim.files(), at)
}

/// Assert the restored `COPY` answers every relation and `queries` as `FILE` does. Returns how
/// many of `queries` `FILE` answers with a row.
fn assert_same(rt: &SimRuntime, log: &[String], queries: &[String], label: &str) -> usize {
    let (src, copy) = (
        open::opened(rt, FILE, &Log::new(log), &open::options(2)),
        open::opened(rt, COPY, &Log::new(log), &open::options(2)),
    );
    for text in every_relation(&src).iter().chain(queries) {
        assert_eq!(answer(&src, text), answer(&copy, text), "{label}: `{text}`");
    }
    let held = queries
        .iter()
        .filter(|text| rows(&src, text).is_ok_and(|rows| rows.is_some_and(|r| !r.is_empty())))
        .count();
    src.close().unwrap();
    copy.close().unwrap();
    held
}

/// The conformance scripts the round trip restores by default; the profile `deep` restores all.
const SCRIPTS: usize = 3;

#[test]
fn a_restored_dump_answers_every_relation_and_query_as_its_source() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    let scripts = corpus::scripts(&dir);
    let n = if every_case() { scripts.len() } else { SCRIPTS };
    let mut answered = 0;
    for (seed, script) in (0u64..).zip((0..n).map(|i| &scripts[i * scripts.len() / n])) {
        let case = script.case(seed, 8);
        let log = vec![case.migration.clone()];
        let queries: Vec<String> = case
            .queries
            .iter()
            .map(adtb_testkit::cases::Query::text)
            .collect();
        let mut sim = Sim::new(seed, Config::default());
        let held = process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new(&log), &open::options(2));
            for w in &case.load {
                run(&db, w).unwrap_or_else(|e| panic!("{}: `{w}`: {e:?}", script.name));
            }
            dump(&db).unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
            db.close().unwrap();
            restore(&rt, RestorePoint::Latest, &no_create())
                .unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
            assert_same(&rt, &log, &queries, &script.name)
        });
        answered += held;
    }
    assert_reached("a query of a restored script answering a row", answered, 8);
}

/// Restore a dump holding a deprecated constructor's rows, a deleted user, roles, a credential
/// verifier, a peer mapping, a setting, audit rows and bundles: every relation answers as its
/// source's.
#[test]
fn a_restore_answers_every_relation_of_the_deployment_as_its_source() {
    let (files, _) = dumped();
    let mut sim = Sim::with_files(2, Config::default(), files);
    process::run(&mut sim, |rt| {
        restore(&rt, RestorePoint::Latest, &no_create()).unwrap();
        assert_same(&rt, &app_log(), &[], "deployed");
    });
}

/// Returns what calling the first query of bundle `name` on `db` answers: its rows or its refusal.
fn outcome(db: &Database<SimRuntime>, name: &str) -> Result<Vec<String>, RejectReason> {
    let called = db
        .registered(name)
        .and_then(|b| b.call(1, &[], &CallOptions::default()));
    match called {
        Ok(Called::Rows(rows)) => Ok(api::printed(rows.value)),
        Err(Error::Rejected { reason }) => Err(reason),
        other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn each_restored_bundle_answers_or_refuses_its_calls_as_its_source() {
    let (files, _) = dumped();
    let mut sim = Sim::with_files(9, Config::default(), files);
    process::run(&mut sim, |rt| {
        let given = OpenOptions {
            registrations: vec![bundle("new-1.0", "", HELLO)],
            ..no_create()
        };
        restore(&rt, RestorePoint::Latest, &given).unwrap();
        let (src, copy) = (
            open::opened(&rt, FILE, &Log::new(app_log()), &open::options(2)),
            open::opened(&rt, COPY, &Log::new(app_log()), &open::options(2)),
        );
        for (name, expected) in bundle_outcomes() {
            assert_eq!(expected, outcome(&src, name), "source {name}");
            assert_eq!(expected, outcome(&copy, name), "restored {name}");
        }
        let owned = "family tool is owned by role web".to_owned();
        for db in [&src, &copy] {
            let authority = db.role_authority();
            authority.create_role("ops").unwrap();
            let session = |role| authority.session(role).unwrap();
            let refused = authority.register(&session("ops"), &bundle("tool-2.0", "", HELLO));
            let denied = RejectReason::Denied {
                detail: owned.clone(),
            };
            assert_eq!(Err(Error::Rejected { reason: denied }), refused.map(drop));
            let new = bundle("new-1.0", "", HELLO);
            authority.register(&session("web"), &new).unwrap();
        }
        src.close().unwrap();
        copy.close().unwrap();
    });
}

const GRANTED: &str = "module app\ngrant read users to web\n";

fn granted_log() -> [String; 2] {
    [APP.to_owned(), GRANTED.to_owned()]
}

/// Returns a device holding `FILE` and its dump, whose log grants to a role its security holds,
/// after a deployment grant.
fn granted() -> Files {
    let mut sim = Sim::new(4, Config::default());
    process::run(&mut sim, |rt| {
        open::opened(&rt, FILE, &Log::new(&[APP.to_owned()]), &open::options(2))
            .close()
            .unwrap();
        deploy(&rt);
        let db = open::opened(&rt, FILE, &Log::new(granted_log()), &open::options(2));
        dump(&db).unwrap();
        db.close().unwrap();
    });
    sim.files()
}

/// Returns the security of the dump in `files` holding only the schema owner and the decoy key.
fn owner_only(files: &Files) -> Files {
    let owner_only = |n: &str, t: &str| match n {
        "security" => {
            let mut decoy = false;
            t.split_inclusive('\n')
                .enumerate()
                .filter(|(i, l)| {
                    if l.starts_with("data ") {
                        decoy = l.starts_with("data catalog::decoy");
                    }
                    *i == 0 || l.starts_with("data ") || decoy || l.contains("roles.key(1),")
                })
                .map(|(_, l)| l)
                .collect()
        }
        _ => t.to_owned(),
    };
    reissued(files, |_| {}, owner_only)
}

/// Restore the dump at `from` to `to` on `rt`, asserting its report and `to` hold the log grant
/// of `FILE` dormant, and `to` no role but the schema owner when `owner` holds.
fn assert_dormant(rt: &SimRuntime, (from, to): (&str, &str), owner: bool) {
    let src = open::opened(rt, FILE, &Log::new(granted_log()), &open::options(2));
    let read = "from g in catalog::grants where g.privilege == \"read\" select g.id";
    let id = answer(&src, read);
    src.close().unwrap();
    let archive = ArchiveTarget::path(from).unwrap();
    let got = restore_report_in(
        rt.clone(),
        (&archive, None),
        to,
        RestorePoint::Latest,
        &no_create(),
    );
    let dormant = Dormant {
        id: id["grants.key(".len()..id.len() - 1].parse().unwrap(),
        grantee: "web".to_owned(),
        privilege: Privilege::Read,
        target: "app::users frozen (id, name)".to_owned(),
    };
    assert_eq!(vec![dormant], got.unwrap().dormant, "{from}");
    let copy = open::opened(rt, to, &Log::new(granted_log()), &open::options(2));
    assert_eq!(id, answer(&copy, read), "{from}");
    let rows = answer(&copy, "from g in catalog::grants select g.dormant");
    assert_eq!("True", rows, "{from}");
    if owner {
        let roles = answer(&copy, "from r in catalog::roles select r.name");
        assert_eq!("\"owner\"", roles, "{from}");
    }
    copy.close().unwrap();
}

#[test]
fn a_dormant_grant_stays_dormant_through_a_dump_and_restore_once_its_role_exists() {
    let mut sim = Sim::with_files(7, Config::default(), owner_only(&granted()));
    process::run(&mut sim, |rt| {
        assert_dormant(&rt, (DUMP, COPY), true);
        let copy = open::opened(&rt, COPY, &Log::new(granted_log()), &open::options(2));
        copy.role_authority().create_role("web").unwrap();
        run(&copy, "dump to \"again\"").unwrap();
        copy.close().unwrap();
        assert_dormant(&rt, ("again", "third.adt"), false);
    });
}

/// Returns the match of the ops that change the names or bytes on the device.
fn changes() -> Match {
    Match::any_of([
        Match::kind(OpKind::Open).creating(),
        Match::kinds([
            OpKind::CreateNew,
            OpKind::CreateDir,
            OpKind::Write,
            OpKind::Allocate,
            OpKind::Remove,
            OpKind::RemoveDir,
            OpKind::Rename,
        ]),
    ])
}

/// Returns the content of each part the dump's manifest in `files` lists, by name.
fn parts(files: &Files) -> Vec<(String, u64)> {
    parts_in(files, DUMP)
}

/// Returns each part of the plaintext dump at `dir` in `files` with its length.
fn parts_in(files: &Files, dir: &str) -> Vec<(String, u64)> {
    let manifest = String::from_utf8_lossy(&files[&format!("{dir}/manifest")]).into_owned();
    manifest
        .lines()
        .filter_map(|l| l.strip_prefix("part "))
        .map(|l| {
            let mut w = l.rsplitn(3, ' ');
            let (_, len, name) = (w.next().unwrap(), w.next().unwrap(), w.next().unwrap());
            (name.to_owned(), len.parse().unwrap())
        })
        .collect()
}

#[test]
fn a_flipped_byte_in_any_part_or_its_padding_is_named_and_nothing_is_written() {
    let (mut files, _) = dumped();
    files.retain(|p, _| p.starts_with("d/"));
    let mut names: Vec<(String, u64)> = parts(&files);
    let manifest_len = files[&format!("{DUMP}/manifest")]
        .iter()
        .position(|&b| b == 0);
    names.push(("manifest".to_owned(), manifest_len.unwrap() as u64));
    let padding = parts(&files).len();
    let within = names[..padding].iter().map(|(name, len)| (name, len / 2));
    let past = names[..padding].iter().map(|(name, len)| (name, *len));
    let (manifest, len) = &names[padding];
    let every = (0..*len).map(|at| (manifest, at));
    let file_len = |name: &str| files[&format!("{DUMP}/{name}")].len() as u64;
    let appended = names[..padding]
        .iter()
        .map(|(name, _)| (name, file_len(name)));
    let mut checked = 0;
    for (name, at) in within.chain(past).chain(appended).chain(every) {
        let mut bad = files.clone();
        let bytes = bad.get_mut(&format!("{DUMP}/{name}")).unwrap();
        if at as usize == bytes.len() {
            bytes.resize(bytes.len() + 4096, 0);
        }
        bytes[at as usize] ^= 0x20;
        let mut sim = Sim::with_files(7, Config::default(), bad.clone());
        let got = process::run(&mut sim, |rt| {
            restore(&rt, RestorePoint::Latest, &no_create())
        });
        assert_eq!(*name, api::damaged_dump_part(got), "{name} at {at}");
        assert_eq!(bad, sim.files(), "{name}: the restore wrote");
        checked += 1;
    }
    assert_reached(
        "a dump part, its padding or a manifest byte damaged",
        checked,
        500,
    );
}

/// Returns the manifest's envelope and snapshot, read from its lines.
fn manifest_of(files: &Files) -> (Envelope, storage::Position) {
    let text = String::from_utf8_lossy(&files[&format!("{DUMP}/manifest")]).into_owned();
    let found = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
            .unwrap()
            .to_owned()
    };
    let (epoch, lsn) = found("snapshot")
        .split_once('/')
        .map(|(e, l)| (e.parse().unwrap(), l.parse().unwrap()))
        .unwrap();
    let envelope = Envelope {
        release: found("release"),
        edition: found("edition"),
        schema_version: found("schema_version").parse().unwrap(),
        schema_hash: found("schema_hash"),
        catalog_version: found("catalog_version").parse().unwrap(),
    };
    (
        envelope,
        storage::Position {
            epoch,
            lsn: Lsn::from_raw(lsn),
        },
    )
}

/// Write a whole dump at `DUMP` from the entries of the one in `files`, `envelope` editing its
/// envelope and `part` each entry's text by name.
fn reissued(
    files: &Files,
    envelope: impl Fn(&mut Envelope),
    part: impl Fn(&str, &str) -> String,
) -> Files {
    with_parts(files, envelope, part, &[])
}

/// Write a whole dump at `DUMP` as [`reissued`] does, `part` editing only text entries, with each
/// entry of `added` in place of the one of its name.
fn with_parts(
    files: &Files,
    envelope: impl Fn(&mut Envelope),
    part: impl Fn(&str, &str) -> String,
    added: &[(&str, &[u8])],
) -> Files {
    let (mut e, snapshot) = manifest_of(files);
    envelope(&mut e);
    let mut entries: BTreeMap<String, Vec<u8>> = parts(files)
        .into_iter()
        .map(|(name, len)| {
            let bytes = &files[&format!("{DUMP}/{name}")][..len as usize];
            if name.ends_with(".arrows") {
                return (name, bytes.to_vec());
            }
            let text = part(&name, std::str::from_utf8(bytes).unwrap());
            (name, text.into_bytes())
        })
        .collect();
    entries.extend(added.iter().map(|(n, b)| ((*n).to_owned(), b.to_vec())));
    let entries: Vec<(String, Vec<u8>)> = entries.into_iter().collect();
    let mut kept = files.clone();
    kept.retain(|p, _| !p.starts_with("d/"));
    let mut sim = Sim::with_files(8, Config::default(), kept);
    process::run(&mut sim, |rt| {
        storage::write_dump(&rt, (None, DUMP), e, snapshot, &entries, None).unwrap();
    });
    sim.files()
}

/// Returns `files` with the text of the dump's manifest before its checksum edited by `edit`, and
/// sealed again.
fn resealed(files: &Files, edit: impl Fn(&str) -> String) -> Files {
    let path = format!("{DUMP}/manifest");
    let padded = files[&path].len();
    let text = String::from_utf8_lossy(&files[&path])
        .trim_end_matches('\0')
        .to_owned();
    let body = edit(&text[..text.rfind("checksum ").unwrap()]);
    let mut sealed = format!("{body}checksum {}\n", storage::manifest_hash(&body)).into_bytes();
    sealed.resize(padded, 0);
    let mut out = files.clone();
    out.insert(path, sealed);
    out
}

/// What a restore of a dump answers.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Restored,
    Damaged(String),
    BackupDamaged(String),
    Invalid(String),
}

/// Returns what a restore of the dump in `files` answers and how many ops it issued that change a
/// path at the target, asserting a refused one changed no file.
fn answered(files: &Files) -> (Answer, u64) {
    let mut sim = Sim::with_files(18, Config::default(), files.clone());
    let (got, changed) = process::run(&mut sim, |rt| {
        rt.arm(changes().prefixed(COPY));
        let got = restore_dump(&rt);
        (got, rt.disarm())
    });
    if got.is_err() {
        assert_eq!(*files, sim.files(), "the refused restore wrote: {got:?}");
    }
    let answer = match got {
        Ok(()) => Answer::Restored,
        Err(Error::Rejected {
            reason: RejectReason::DumpDamaged { part },
        }) => Answer::Damaged(part),
        Err(Error::Rejected {
            reason: RejectReason::BackupDamaged { part },
        }) => Answer::BackupDamaged(part),
        Err(Error::Rejected {
            reason: RejectReason::Invalid { detail },
        }) => Answer::Invalid(detail),
        Err(e) => panic!("{e:?}"),
    };
    (answer, changed)
}

/// Returns `files` with the dump's manifest holding `lines`, sealed.
fn sealed_with(files: &Files, lines: &[String]) -> Files {
    resealed(files, |_| lines.iter().map(|l| format!("{l}\n")).collect())
}

/// A manifest edit: what it is, the manifest's lines after it, and what a restore answers.
type Edit = (String, Vec<String>, Answer);

/// The lines of a manifest before its checksum.
const HEADER: usize = 11;

/// Returns the device holding only the dump of [`dumped`], and its manifest's lines before the
/// checksum.
fn dump_only() -> (Files, Vec<String>) {
    let (mut files, _) = dumped();
    files.retain(|p, _| p.starts_with("d/"));
    let text = String::from_utf8_lossy(&files[&format!("{DUMP}/manifest")]).into_owned();
    let lines: Vec<String> = text
        .trim_end_matches('\0')
        .lines()
        .filter(|l| !l.starts_with("checksum "))
        .map(str::to_owned)
        .collect();
    let header = lines.iter().take_while(|l| !l.starts_with("part ")).count();
    assert_eq!(HEADER, header);
    (files, lines)
}

/// Returns the refusal of a manifest of backup format `format`.
fn unread_format(format: &str) -> Answer {
    Answer::Invalid(format!("this engine does not read backup format {format}"))
}

fn manifest_damaged() -> Answer {
    Answer::Damaged("manifest".to_owned())
}

fn part_name(line: &str) -> String {
    let words: Vec<&str> = line.rsplitn(3, ' ').collect();
    words[2]["part ".len()..].to_owned()
}

/// Returns each line of `lines` dropped, duplicated, swapped with the next and its key renamed.
fn line_edits(lines: &[String]) -> Vec<Edit> {
    let kind = &lines[1];
    let backup = || Answer::BackupDamaged("manifest".to_owned());
    let judged = |edited: &[String]| match (edited[1] == *kind, edited[0] == lines[0]) {
        (true, _) => manifest_damaged(),
        (false, true) if edited.contains(kind) => unread_format("2"),
        (false, _) => backup(),
    };
    let mut cases = Vec::new();
    for i in 0..lines.len() {
        let mut dropped = lines.to_vec();
        dropped.remove(i);
        let expect = match i {
            1 => unread_format("2"),
            i if i < HEADER => judged(&dropped),
            i if part_name(&lines[i]) == "security" => {
                Answer::Damaged("bundles/tool-1.0".to_owned())
            }
            i if part_name(&lines[i]).ends_with(".txt") || part_name(&lines[i]) == "requests" => {
                Answer::Restored
            }
            i => Answer::Damaged(part_name(&lines[i])),
        };
        cases.push((format!("drop {i}"), dropped, expect));
        let mut twice = lines.to_vec();
        twice.insert(i, lines[i].clone());
        let expect = judged(&twice);
        cases.push((format!("duplicate {i}"), twice, expect));
        if i + 1 < lines.len() {
            let mut swapped = lines.to_vec();
            swapped.swap(i, i + 1);
            let expect = judged(&swapped);
            cases.push((format!("swap {i}"), swapped, expect));
        }
    }
    for i in 0..HEADER {
        let mut renamed = lines.to_vec();
        renamed[i] = format!("x{}", lines[i]);
        let expect = if i == 1 {
            unread_format("2")
        } else {
            manifest_damaged()
        };
        cases.push((format!("rename key {i}"), renamed, expect));
    }
    cases
}

/// Returns each field of the header of `lines` set to edge values.
fn field_edits(lines: &[String]) -> Vec<Edit> {
    let at = |key: &str| {
        lines
            .iter()
            .position(|l| l.starts_with(&format!("{key} ")))
            .unwrap()
    };
    let field = |key: &str, value: &str| {
        let mut edited = lines.to_vec();
        edited[at(key)] = format!("{key} {value}");
        edited
    };
    let max = u64::MAX.to_string();
    let (epoch, lsn) = lines[at("snapshot")]["snapshot ".len()..]
        .split_once('/')
        .unwrap();
    let log = || Answer::Damaged("log".to_owned());
    let value = |key: &str| lines[at(key)][key.len() + 1..].to_owned();
    let (edition, catalog) = (value("edition"), value("catalog_version"));
    let unread = |edition: &str, dumped: &str| {
        Answer::Invalid(format!(
            "this engine does not read a dump of edition {edition} and catalog version {dumped}: \
             it reads catalog version {catalog}, and refuses a dump of another development \
             build by its catalog version"
        ))
    };
    [
        ("format", "0".to_owned(), unread_format("0")),
        ("format", "1".to_owned(), unread_format("1")),
        (
            "format",
            u32::MAX.to_string(),
            unread_format(&u32::MAX.to_string()),
        ),
        ("format", max.clone(), manifest_damaged()),
        ("schema_version", "0".to_owned(), log()),
        ("schema_version", max.clone(), log()),
        ("catalog_version", "0".to_owned(), unread(&edition, "0")),
        ("catalog_version", max.clone(), unread(&edition, &max)),
        ("snapshot", format!("0/{lsn}"), manifest_damaged()),
        ("snapshot", format!("{max}/{lsn}"), manifest_damaged()),
        ("snapshot", format!("{epoch}/0"), Answer::Restored),
        ("snapshot", format!("{epoch}/{max}"), Answer::Restored),
        ("release", "0.0.1-other".to_owned(), Answer::Restored),
        ("edition", "1999".to_owned(), unread("1999", &catalog)),
        ("schema_hash", "ab".repeat(32), log()),
        ("kind", "dumps".to_owned(), unread_format("2")),
        ("data", "text".to_owned(), manifest_damaged()),
        ("encrypted", "1".to_owned(), manifest_damaged()),
    ]
    .into_iter()
    .map(|(key, value, expect)| (format!("{key} {value}"), field(key, &value), expect))
    .collect()
}

/// Returns each part line of `lines` with its length, hash and name edited.
fn part_edits(lines: &[String]) -> Vec<Edit> {
    let mut cases = Vec::new();
    for i in HEADER..lines.len() {
        let w: Vec<&str> = lines[i].rsplitn(3, ' ').collect();
        let (name, len, hash) = (part_name(&lines[i]), w[1], w[0]);
        let past = len.parse::<u64>().unwrap() + 4096;
        let zero = "0".repeat(64);
        for (what, line, damaged) in [
            ("len 0", format!("part {name} 0 {hash}"), name.clone()),
            (
                "len past the file",
                format!("part {name} {past} {hash}"),
                name.clone(),
            ),
            (
                "len max",
                format!("part {name} {} {hash}", u64::MAX),
                name.clone(),
            ),
            ("hash 0", format!("part {name} {len} {zero}"), name.clone()),
            (
                "name",
                format!("part {name}x {len} {hash}"),
                format!("{name}x"),
            ),
        ] {
            let mut edited = lines.to_vec();
            edited[i] = line;
            cases.push((format!("{what} {name}"), edited, Answer::Damaged(damaged)));
        }
        let hostile_names = ["../ids", "..", "data/.", "ids/x", "data/../log", "/ids", ""];
        for hostile in hostile_names.into_iter().filter(|_| i == HEADER) {
            let mut edited = lines.to_vec();
            edited[i] = format!("part {hostile} {len} {hash}");
            cases.push((
                format!("name `{hostile}` for {name}"),
                edited,
                manifest_damaged(),
            ));
        }
    }
    cases
}

/// Assert a restore of each of `cases` over `files` answers as it states, and that one refused
/// before a data part issued no op changing a path at the target.
fn assert_answers(files: &Files, cases: &[Edit]) -> usize {
    for (label, edited, expect) in cases {
        let (got, changed) = answered(&sealed_with(files, edited));
        assert_eq!(*expect, got, "{label}");
        let built = match expect {
            Answer::Restored => true,
            Answer::Damaged(part) => part.starts_with("data/") || part == "empty",
            _ => false,
        };
        assert!(
            built || changed == 0,
            "{label}: {changed} ops at the target before refusing"
        );
    }
    cases.len()
}

#[test]
fn every_edit_of_a_dump_manifest_is_refused_naming_what_it_damaged_or_restores_as_stated() {
    let (files, lines) = dump_only();
    let cases: Vec<Edit> = [line_edits(&lines), field_edits(&lines), part_edits(&lines)]
        .into_iter()
        .flatten()
        .collect();
    let checked = assert_answers(&files, &cases);
    assert_reached("a manifest edit restored", checked, 100);
    let empty = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
    let mut with_empty = lines;
    with_empty.push(format!("part empty 0 {empty}"));
    with_empty[HEADER..].sort();
    let mut files = files;
    files.insert(format!("{DUMP}/empty"), Vec::new());
    let case = (
        "an empty part".to_owned(),
        with_empty,
        Answer::Damaged("empty".to_owned()),
    );
    assert_answers(&files, &[case]);
}

/// A dump the text edit searches edit, named in each label, with the log it restores under.
struct Fixture {
    name: &'static str,
    files: Files,
    log: Vec<String>,
    /// Whether the profile `deep` edits only the rows of `ids` whose key the log does not
    /// determine.
    undetermined: bool,
}

/// Returns the fixture of the dump of `FILE`.
fn dumped_fixture() -> Fixture {
    Fixture {
        name: "dumped",
        files: dump_only().0,
        log: app_log(),
        undetermined: false,
    }
}

/// Returns the fixture of a dump whose log grants to a role.
fn granted_fixture() -> Fixture {
    let mut files = granted();
    files.retain(|p, _| p.starts_with("d/"));
    Fixture {
        name: "granted",
        files,
        log: granted_log().to_vec(),
        undetermined: true,
    }
}

/// Drop the row of `IdleLimit`, at its default, from the `settings` of a dump: it is refused
/// naming `settings`.
#[test]
fn a_dump_missing_a_setting_row_is_refused_naming_settings() {
    let fixture = dumped_fixture();
    let dropped = |text: &str| {
        let kept: String = (text.split_inclusive('\n'))
            .filter(|l| !l.starts_with("IdleLimit { "))
            .collect();
        assert_eq!(
            text.lines().count() - 1,
            kept.lines().count(),
            "one row dropped"
        );
        kept
    };
    let files = reissued(
        &fixture.files,
        |_| {},
        |n, t| {
            if n == "settings" {
                dropped(t)
            } else {
                t.to_owned()
            }
        },
    );
    let got = match restored_as(&files, &fixture.log) {
        Restore::Refused(answer, _) => answer,
        other => panic!("the dump restores: {other:?}"),
    };
    assert_eq!(Answer::Damaged("settings".to_owned()), got);
}

/// A dump whose `settings` holds `FeedRetention`, a setting the engine does not act on, at another
/// value than its default is refused naming the setting, writing nothing.
#[test]
fn a_dump_holding_a_setting_not_in_effect_at_another_value_is_refused_naming_it() {
    let fixture = dumped_fixture();
    let held = |text: &str| {
        let from = "FeedRetention { id: settings.key(202), keep: 7d }";
        assert!(text.contains(from), "the dump holds the default row");
        text.replace(from, "FeedRetention { id: settings.key(202), keep: 8d }")
    };
    let files = reissued(
        &fixture.files,
        |_| {},
        |n, t| {
            if n == "settings" {
                held(t)
            } else {
                t.to_owned()
            }
        },
    );
    let refused =
        Answer::Invalid("setting FeedRetention does not take effect in this engine yet".into());
    assert_eq!(refused, answered(&files).0);
}

/// Plant in a dump parts the schema has no relation for and a part of another constructor's rows.
#[test]
fn a_planted_part_is_refused_naming_it() {
    let (files, _) = dump_only();
    let entry = |name: &str| {
        let (_, len) = parts(&files).into_iter().find(|(n, _)| n == name).unwrap();
        files[&format!("{DUMP}/{name}")][..len as usize].to_vec()
    };
    let circles = entry("data/app::shapes.Circle.arrows");
    let users = entry("data/app::users.User.arrows");
    let planted: [(&str, &[u8]); 5] = [
        ("data/app::shapes.Square.arrows", &circles),
        ("data/app::shapes.Dot.arrows", &users),
        ("data/app::zz.Z.txt", b"x"),
        ("data/app::zz.Z.arrows", b"x"),
        ("bundles/zz-1", b"x"),
    ];
    for (name, bytes) in planted {
        let bad = with_parts(&files, |_| {}, |_, t| t.to_owned(), &[(name, bytes)]);
        assert_eq!(
            Answer::Damaged(name.to_owned()),
            answered(&bad).0,
            "{name} planted"
        );
    }
}

#[test]
fn a_refused_restore_to_a_nested_path_removes_the_directories_it_made_and_no_other() {
    let (mut files, _) = dumped();
    files.insert("keep/mine".to_owned(), b"mine".to_vec());
    let bad = reissued(
        &files,
        |_| {},
        |n, t| match n {
            "ids" => t.replacen("types.key(1024)", "types.key(1030)", 1),
            _ => t.to_owned(),
        },
    );
    let mut sim = Sim::with_files(19, Config::default(), bad.clone());
    let got = process::run(&mut sim, |rt| {
        let archive = ArchiveTarget::path(DUMP).unwrap();
        restore_in(
            rt,
            &archive,
            "keep/a/b/copy.adt",
            RestorePoint::Latest,
            &no_create(),
        )
        .map(drop)
    });
    assert_eq!("ids", api::damaged_dump_part(got));
    let mut io_sim = sim;
    let dirs = process::run(&mut io_sim, |rt| {
        let mut io = rt.io();
        let listed = adtb_testkit::common::complete(
            &rt,
            &mut io,
            Op::List {
                dir: "keep".to_owned(),
            },
        );
        listed.result
    });
    let Ok(crate::runtime::Done::Listed(left)) = dirs else {
        panic!("{dirs:?}");
    };
    assert_eq!(vec!["keep/mine".to_owned()], left);
    assert_eq!(bad, io_sim.files());
}

const FAILURES: u64 = 4;
const CRASH_POINTS: u64 = 4;
const CRASH_IMAGES: usize = 2;

fn is_aside(path: &str) -> bool {
    path.contains(".partial-")
}

/// Accept every op but a close and a timer.
fn searched() -> Match {
    Match::any().except(Match::kinds([OpKind::Close, OpKind::Timer]))
}

/// Returns whether an op is a rename to a name of the restore's own, past the renames of the
/// create of the file it restores into.
fn publishes(kind: OpKind, path: Option<&str>) -> bool {
    kind == OpKind::Rename && path.is_some_and(|p| !is_aside(p))
}

/// Returns whether a rename moves a name of the restored file's create out of its reserved
/// directory: the log's when `log`, else the file's.
fn leaves_creating(from: &str, log: bool) -> bool {
    from.starts_with(&format!("{COPY}.partial-"))
        && from.contains(".creating/")
        && from.ends_with("-log") == log
}

/// Assert `files` holds no part of a restore at `COPY`, or a whole one answering as its source.
fn assert_restored_or_absent(files: &Files, seed: u64, label: &str) {
    let finals: Vec<&String> = files.keys().filter(|p| !is_aside(p)).collect();
    let has_file = finals.iter().any(|p| *p == COPY);
    let has_log = finals
        .iter()
        .any(|p| p.starts_with(&format!("{COPY}-log/")));
    if !has_file {
        return;
    }
    assert!(has_log, "{label}: a file without its log");
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt| assert_same(&rt, &app_log(), &[], label));
}

fn restore_dump(rt: &SimRuntime) -> Result<(), Error> {
    restore(rt, RestorePoint::Latest, &no_create())
}

fn reads_the_created_file(op: &Struck) -> bool {
    op.kind() == OpKind::Read
        && op
            .path()
            .is_some_and(|p| p.starts_with(&format!("{COPY}.partial-")) && p.contains(".creating/"))
}

fn lists_the_restored_log(op: &Struck) -> bool {
    op.kind() == OpKind::List
        && op
            .path()
            .is_some_and(|p| p.starts_with(&format!("{COPY}.partial-")) && p.ends_with("-log"))
}

type Strikes = fn(&Struck) -> bool;

/// Failed ops the default profile always searches: a read while the new file is formatted, a read
/// of a catalog page while the new file first opens, and the listing of its log when it reopens.
const PINNED: [(u64, Strikes); 3] = [
    (95, reads_the_created_file),
    (106, reads_the_created_file),
    (936, lists_the_restored_log),
];

#[test]
fn a_restore_with_any_op_failed_publishes_all_or_nothing() {
    let (base, _) = dumped();
    let workload = |rt: &SimRuntime| {
        rt.arm(searched());
        let got = restore_dump(rt);
        rt.disarm();
        got
    };
    let pinned = PINNED.map(|(at, _)| at);
    let mut struck = Vec::new();
    search::each_fatal_failure_at_every_name(
        &base,
        11,
        FAILURES,
        (&pinned, &publishes),
        &workload,
        &mut |failed| {
            let label = format!("op {} {}", failed.at, failed.struck);
            struck.push((
                failed.struck.kind(),
                failed.struck.path().unwrap_or_default().to_owned(),
            ));
            if let Some((_, strikes)) = PINNED.iter().find(|(at, _)| *at == failed.at) {
                assert!(strikes(&failed.struck), "{label}: the pinned op moved");
            }
            match &failed.out {
                Some(Ok(())) => assert!(
                    failed.files.contains_key(COPY),
                    "{label}: nothing published"
                ),
                Some(Err(e)) => {
                    match e {
                        Error::Fatal {
                            reason: FatalReason::Storage { .. },
                        } => {}
                        Error::Fatal {
                            reason: FatalReason::Quarantined { what },
                        } => assert_eq!("the database", what, "{label}"),
                        e => panic!("{label}: {e:?}"),
                    }
                    assert!(
                        !failed.files.contains_key(COPY)
                            || (failed.struck.kind(), failed.struck.path())
                                == (OpKind::SyncDir, Some("")),
                        "{label}: published, {e:?}"
                    );
                }
                None => {}
            }
            assert_restored_or_absent(&failed.files, 11, &label);
        },
    );
    assert_publish_failed(&struck);
    let failed_out = |log: bool| {
        let out = |p: &String| is_aside(p) && p.ends_with("-log") == log;
        struck.iter().any(|(k, p)| *k == OpKind::Rename && out(p))
    };
    assert_eq!(
        (true, true),
        (failed_out(true), failed_out(false)),
        "failed renames of the log and the file out of the create's reserved directory: \
         {struck:#?}"
    );
}

/// Assert `struck`, the kind and path of each failed op of a restore in order, holds each step of
/// the restored file's publish after the rename out of its reserved directory: the two directory
/// forces, the marker's and the reserved directory's removal and the parent's force, then the
/// renames of the log and the file to their own names.
fn assert_publish_failed(struck: &[(OpKind, String)]) {
    let reserved = |p: &str| p.starts_with(&format!("{COPY}.partial-")) && p.ends_with(".creating");
    let at = |kind: OpKind, path: &dyn Fn(&str) -> bool| {
        struck
            .iter()
            .position(|(k, p)| *k == kind && path(p))
            .unwrap_or_else(|| panic!("no failed {kind:?} of the publish: {struck:#?}"))
    };
    let marker = at(OpKind::Remove, &|p| p.ends_with(".creating/id"));
    let parent = |p: &str| p.is_empty();
    let steps = [
        (OpKind::SyncDir, &reserved as &dyn Fn(&str) -> bool),
        (OpKind::SyncDir, &parent),
        (OpKind::Remove, &|p: &str| p.ends_with(".creating/id")),
        (OpKind::RemoveDir, &reserved),
        (OpKind::SyncDir, &parent),
    ];
    for (i, (kind, path)) in steps.iter().enumerate() {
        let (k, p) = &struck[marker + i - 2];
        assert!(*k == *kind && path(p), "publish step {i}: {k:?} of {p:?}");
    }
    at(OpKind::Rename, &|p| p == format!("{COPY}-log"));
    at(OpKind::Rename, &|p| p == COPY);
}

/// Space: a crash at each event of a restore around every rename, the renames out of the
/// restored file's reserved directory among them, and of a restore whose file's rename out of it
/// fails, around the rename of the log back into it.
#[test]
fn a_restore_crashed_anywhere_leaves_nothing_or_the_whole_file() {
    let (base, _) = dumped();
    let workload = |rt: &SimRuntime| {
        rt.arm(searched());
        restore_dump(rt).unwrap();
        rt.disarm();
    };
    let renamed = search::each_crash(
        &base,
        12,
        CRASH_POINTS,
        CRASH_IMAGES,
        Box::new(workload),
        &|image| image.contains_key(COPY),
        &mut |at, image| assert_restored_or_absent(&image, at as u64, &format!("event {at}")),
    );
    let out = |log: bool| renamed.iter().any(|(from, _)| leaves_creating(from, log));
    assert_eq!(
        (true, true),
        (out(true), out(false)),
        "crashes at the renames of the log and the file out of the reserved directory: \
         {renamed:#?}"
    );
    let undone = |rt: &SimRuntime| {
        let file_out = Match::kind(OpKind::Rename)
            .from_containing(".creating/")
            .except(Match::any().suffixed("-log"));
        let failed = rt.logged(file_out.clone());
        rt.plan(Plan::new().rule(file_out, Action::Fail(IoError::Failed)));
        rt.arm(searched());
        let got = restore_dump(rt);
        rt.disarm();
        let renamed: Vec<String> = failed
            .entries()
            .iter()
            .filter_map(|op| op.path().map(str::to_owned))
            .collect();
        let [aside] = &renamed[..] else {
            panic!("one failed rename of the file: {renamed:?}");
        };
        let detail = format!("`{aside}`: other error");
        let storage = Error::Fatal {
            reason: FatalReason::Storage { detail },
        };
        assert_eq!(Err(storage), got);
        Vec::new()
    };
    let renamed = search::each_crash_image(
        &base,
        12,
        CRASH_POINTS,
        CRASH_IMAGES,
        Box::new(undone),
        &mut |at, image| {
            assert_restored_or_absent(&image, at as u64, &format!("undone, event {at}"));
        },
    );
    let back = |(from, to): &(String, String)| {
        is_aside(from) && from.ends_with("-log") && to.contains(".creating/")
    };
    assert!(
        renamed.iter().any(back),
        "a crash at the rename of the log back into the reserved directory: {renamed:#?}"
    );
}

/// Assert `files` holds no dump at `DUMP`, or a whole one that restores.
fn assert_dumped_or_absent(files: &Files, seed: u64, label: &str) {
    let manifest = format!("{DUMP}/manifest");
    let finals: BTreeSet<&String> = files.keys().filter(|p| p.starts_with("d/")).collect();
    if !files.contains_key(&manifest) {
        assert!(finals.is_empty(), "{label}: {finals:?}");
        return;
    }
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        restore(&rt, RestorePoint::Latest, &no_create())
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        assert_same(&rt, &app_log(), &[], label);
    });
}

/// Returns the device of [`dumped`] before its dump, with the database closed.
pub(in crate::api) fn undumped() -> Files {
    let (mut files, _) = dumped();
    files.retain(|p, _| !p.starts_with("d/"));
    files
}

fn armed_dump(rt: &SimRuntime) -> Result<(), Error> {
    let db = open::open(rt, FILE, &Log::new(app_log()), &open::options(2)).unwrap();
    rt.arm(searched().prefixed(DUMP));
    let got = dump(&db);
    rt.disarm();
    db.close().unwrap();
    got
}

#[test]
fn a_dump_with_any_op_failed_writes_all_or_nothing() {
    let base = undumped();
    search::each_failure(&base, 13, FAILURES, &armed_dump, &mut |failed| {
        let label = format!("op {} {}", failed.at, failed.struck);
        let whole = failed.files.contains_key(&format!("{DUMP}/manifest"));
        match &failed.out {
            Ok(()) => assert!(whole, "{label}: answered success with no manifest"),
            Err(e) => assert!(!whole, "{label}: a manifest after the failure {e:?}"),
        }
        assert_dumped_or_absent(&failed.files, 13, &label);
    });
}

#[test]
fn a_dump_crashed_anywhere_leaves_nothing_or_the_whole_dump() {
    let base = undumped();
    search::each_crash(
        &base,
        14,
        CRASH_POINTS,
        CRASH_IMAGES,
        Box::new(|rt| armed_dump(rt).unwrap()),
        &|image| image.contains_key(&format!("{DUMP}/manifest")),
        &mut |at, image| assert_dumped_or_absent(&image, at as u64, &format!("event {at}")),
    );
}

/// Returns `files` with the dump's `security` entry holding of `catalog::decoy` only the document
/// line, or no document of it at all when `document` is false.
fn decoy_edited(files: &Files, document: bool) -> Files {
    reissued(
        files,
        |_| {},
        |n, t| match n {
            "security" => {
                let mut decoy = false;
                t.split_inclusive('\n')
                    .filter(|l| {
                        if l.starts_with("data ") {
                            decoy = l.starts_with("data catalog::decoy");
                            return !decoy || document;
                        }
                        !decoy
                    })
                    .collect()
            }
            _ => t.to_owned(),
        },
    )
}

/// A `security` entry of a build before `catalog::decoy`, holding no document of it, restores and
/// the restored file holds a decoy key; one whose document holds no row is damaged.
#[test]
fn a_security_entry_restores_without_a_decoy_document_and_not_with_an_empty_one() {
    let (files, _) = dumped();
    let (got, _) = answered(&decoy_edited(&files, true));
    assert_eq!(Answer::Damaged("security".to_owned()), got);
    let mut sim = Sim::with_files(18, Config::default(), decoy_edited(&files, false));
    process::run(&mut sim, |rt| {
        restore_dump(&rt).unwrap();
        let copy = open::opened(&rt, COPY, &Log::new(app_log()), &open::options(2));
        let decoy = copy.role_authority().verifier("nobody");
        assert!(
            matches!(decoy, Ok(crate::Credential::Decoy(_))),
            "{decoy:?}"
        );
        copy.close().unwrap();
    });
}

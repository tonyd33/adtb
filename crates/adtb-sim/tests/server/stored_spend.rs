//! Contract: work over what a database holds is charged to no text. Over a file whose schema is
//! past the allowance of any text, each command and call of the API answers as it does with no
//! limit.

use std::path::{Path, PathBuf};
use std::time::Duration;

use adtb::{
    ArchiveTarget, CallOptions, Capability, Database, Log, OpenOptions, Registration, RestorePoint,
    TxnOptions,
};
use adtb_lang::limit::{BASE_SPEND, SPEND_PER_TOKEN};
use adtb_sim::SimRuntime;
use adtb_simkit::api::{printed, query};
use adtb_simkit::open::{self, options};
use adtb_testkit::common::sleep;
use adtb_testkit::process::once;
use adtb_testkit::profile::every_case;
use adtb_testkit::scratch::Scratch;

const FILE: &str = "app.adt";

/// The allowance of a text past its tokens once the file holds its schema.
const LOW: usize = 1 << 12;

/// The constraints of the schema, each of [`READS`] chained reads.
const CONSTRAINTS: usize = 2;
const READS: usize = 6;

const CALLS: &str = "import app
query names () -> Set Text = from n in nodes select n.name
txn add (t: Text) -> Key nodes =
  transact
    let n = insert nodes.Leaf { prev: nodes.key(1), name: t }
    return key n
fn twice (n: I64) -> I64 = n + n
query doubled () -> Set I64 = from n in nodes select twice(scalar_len(n.name))
";

const NODES: &str = "module app
add module app
add type Node { id: Key nodes, prev: Key nodes, name: Text } = Leaf | Inner { depth: I64 }
add relation nodes : Node key id generate sequence
  index (prev)
";

/// Returns the migration adding the constraints and a function beside each.
fn constrained() -> String {
    let binds = (1..READS).map(|k| format!(", n{k} in nodes"));
    let binds: String = binds.collect();
    let links = (1..READS).map(|k| format!("n{k}.id == n{}.prev and ", k - 1));
    let links: String = links.collect();
    let last = READS - 1;
    let each = (0..CONSTRAINTS).map(|i| {
        format!(
            "add constraint far{i} = from n0 in nodes{binds} where {links}n{last}.name == \"far{i}\" \
             select n0\ndefine fn len{i} (t: Text) -> I64 = scalar_len(t) + {i}\n"
        )
    });
    format!("module app\n{}", each.collect::<String>())
}

const GRANTED: &str = "grant read nodes, insert nodes to web with grant option
";

/// A migration of no declaration a constraint reads, as `apply migrations` runs it.
const UNRELATED: &str = "module app
add type Label = { id: Key labels, text: Text }
add relation labels : Label key id generate sequence
";

/// A migration an open applies: one more relation, a constraint dropped, and a field every other
/// constraint and each bundle reads renamed.
const OPENED: &str = "module app
add type Mark = { id: Key marks, text: Text }
add relation marks : Mark key id generate sequence
drop constraint far0
rename field Node.name to title
";

/// What the steps of one run read and answer.
struct Run<'a> {
    rt: &'a SimRuntime,
    dir: &'a Path,
    log: Vec<String>,
    /// The hash of each version of the log before the allowance is low.
    hashes: [String; 2],
    answers: Vec<(String, String)>,
}

impl Run<'_> {
    fn log(&self) -> Log {
        Log::new(self.log.iter().cloned())
    }

    fn note<T: std::fmt::Debug, E: std::fmt::Debug>(&mut self, what: &str, got: Result<T, E>) {
        let got = match got {
            Ok(rows) => format!("{rows:?}"),
            Err(e) => format!("refused: {e:?}"),
        };
        self.answers.push((what.to_owned(), got));
    }

    /// Note what opening `name` gave. Returns the database.
    fn noted<E: std::fmt::Debug>(
        &mut self,
        name: &str,
        got: Result<Database<SimRuntime>, E>,
    ) -> Option<Database<SimRuntime>> {
        let (db, got) = match got {
            Ok(db) => (Some(db), Ok(())),
            Err(e) => (None, Err(e)),
        };
        self.note(&format!("open {name}"), got);
        db
    }

    /// Returns the text of bundle `name` pinned at version `pin`.
    fn file(&self, name: &str, pin: usize) -> String {
        let hash = &self.hashes[pin - 1];
        format!("bundle {name} pins {pin} ({hash}) edition \"2026-10\"\n{CALLS}")
    }

    fn bundle(&self, name: &str, pin: usize) -> Registration {
        Registration::bundle(self.file(name, pin)).expect("a bundle file")
    }

    fn text(&mut self, db: &Database<SimRuntime>, text: &str) {
        let got = db.query_text(text, &[], &CallOptions::default());
        let got = got.map(|r| r.items.into_iter().map(printed).collect::<Vec<_>>());
        self.note(text, got);
    }

    /// Run `text`, which starts a job, and wait for the job's end.
    fn job(&mut self, db: &Database<SimRuntime>, text: &str) {
        self.text(db, text);
        while !query(db, "from j in sys::jobs select j.id").is_empty() {
            sleep(self.rt, Duration::from_millis(50));
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

/// Every command and call over the file, the last step of each a read of what it left.
fn steps(run: &mut Run<'_>) {
    let early = OpenOptions {
        registrations: vec![run.bundle("early-1.0", 1)],
        create: None,
        ..options(2)
    };
    let got = open::open(run.rt, FILE, &run.log(), &early);
    let Some(db) = run.noted(FILE, got) else {
        return;
    };
    let read = "from n in nodes select n.name";
    for text in [
        read,
        "insert nodes.Leaf { prev: nodes.key(1), name: \"b\" }",
        "update n in nodes.Leaf where n.name == \"b\" set Leaf { n with name: \"c\" }",
        "delete n in nodes where n.name == \"e\"",
        "explain from n in nodes select n.name",
        "explain insert nodes.Leaf { prev: nodes.key(1), name: \"d\" }",
        "verify",
        "vacuum nodes",
        "print schema",
        "finalize upgrade",
        "set setting RetentionWindow = { length: 1h }",
        "dump to \"d\"",
        "backup to \"b\"",
        "restore from \"d\" to \"restored.adt\"",
        "restore from \"b\" to \"copied.adt\"",
        "ledger digest",
        read,
    ] {
        run.text(&db, text);
    }
    run.job(&db, "reindex nodes offline");
    run.job(&db, "reindex nodes online");
    run.job(&db, "compact into \"small.adt\"");
    let stopped = query(&db, "from f in sys::verify_findings select f");
    assert_eq!(Vec::<String>::new(), stopped, "each job ends as it should");
    let first = db.query_text(
        "insert nodes.Leaf { prev: nodes.key(1), name: \"p\" }",
        &[],
        &CallOptions::default(),
    );
    let first = first.expect("a write").commit.expect("a position");
    run.text(
        &db,
        &format!(
            "at commit Position {{ epoch: {}, lsn: {}, history: {} }} pins 1 ({}) {{ {read} }}",
            first.epoch, first.lsn, first.history, run.hashes[0]
        ),
    );
    let checks = db.explain_checks("app::far0");
    run.note("explain_checks", checks.map(|c| c.len()));
    run.note("verify()", db.verify(None).map(printed));
    let calls = db.registered("early-1.0").expect("the bundle binds");
    for (ordinal, args) in [
        (1, vec![]),
        (2, vec![adtb::Value::Text("e".into())]),
        (3, vec![]),
    ] {
        let got = calls.call(ordinal, &args, &CallOptions::default());
        run.note(&format!("call {ordinal}"), got.map(|_| ()));
    }
    let mut txn = db.begin(&TxnOptions::default()).expect("a transaction");
    let got = txn.query_text(read, &[], &Default::default());
    run.note("a text in a transaction", got.map(|_| ()));
    run.note("commit", txn.commit(None).map(drop));

    let later = run.path("later.adb");
    std::fs::write(&later, run.file("later-1.0", 2)).expect("a scratch file");
    let latest = run.path("latest.adb");
    std::fs::write(&latest, run.file("later-1.1", 1)).expect("a scratch file");
    let next = run.path("0003-labels.adt");
    std::fs::write(&next, UNRELATED).expect("a scratch file");
    run.rt.take_in(run.dir, &|_| true);
    let authority = db.role_authority();
    let web = authority.session("web").expect("the role's session");
    authority
        .grant_capability("web", Capability::Adhoc, false)
        .expect("the capability is granted");
    let by_role = run.bundle("web-1.0", 2);
    run.note(
        "register as a role",
        authority.register(&web, &by_role).map(drop),
    );
    run.text(&db, &format!("register bundle \"{}\"", later.display()));
    run.text(&db, &format!("register bundle \"{}\"", latest.display()));
    run.text(&db, &format!("apply migrations \"{}\"", next.display()));
    run.log.push(UNRELATED.to_owned());
    run.text(&db, "from l in labels select l.text");
    run.text(&db, "supersede bundle later-1.0 by later-1.1");
    run.text(&db, "retire bundle later-1.0");
    run.text(&db, "retire bundle web-1.0");
    run.note("close", db.close());

    run.log.push(OPENED.to_owned());
    for name in [FILE, "restored.adt"] {
        let got = open::open(run.rt, name, &run.log(), &early);
        if let Some(db) = run.noted(name, got) {
            run.text(&db, "from n in nodes select n.title");
            run.note("close", db.close());
        }
    }
    let archive = |name: &str| ArchiveTarget::path(name).expect("a relative path");
    for name in ["d", "b"] {
        let to = format!("again-{name}.adt");
        let got = adtb::restore_in(
            run.rt.clone(),
            &archive(name),
            &to,
            RestorePoint::Latest,
            &options(2),
        );
        run.note(&format!("restore_in {to}"), got);
    }
    let log = run.log();
    let proof = adtb::prove_in(run.rt.clone(), &archive("b"), &log, &options(2));
    run.note("prove_in", proof.map(drop));
}

/// Returns the hash of the version `db` is at.
fn hash(db: &Database<SimRuntime>) -> String {
    let schema = query(db, "print schema").concat();
    let (_, after) = schema.split_once(" hash ").expect("the version's hash");
    after.chars().take(64).collect()
}

/// Returns what each step answers over the file, the allowance held to `low` past its creation.
fn answers(low: Option<usize>) -> Vec<(String, String)> {
    let dir = Scratch::new("stored-spend", "steps");
    let base = dir.path().to_path_buf();
    once(817, |rt| {
        let log = vec![NODES.to_owned(), constrained() + GRANTED];
        let db = open::open(&rt, FILE, &Log::new([NODES]), &options(2)).expect("the file is new");
        db.role_authority().create_role("web").expect("a new role");
        let first = hash(&db);
        db.close().expect("the file closes");
        let db = open::open(&rt, FILE, &Log::new(&log), &options(2)).expect("the log applies");
        let hashes = [first, hash(&db)];
        db.query_text(
            "insert nodes.Leaf { id: nodes.key(1), prev: nodes.key(1), name: \"a\" }",
            &[],
            &CallOptions::default(),
        )
        .expect("the row is written");
        db.close().expect("the file closes");
        let _low = low.map(|low| (BASE_SPEND.hold(low), SPEND_PER_TOKEN.hold(8)));
        let mut run = Run {
            rt: &rt,
            dir: &base,
            log,
            hashes,
            answers: Vec::new(),
        };
        steps(&mut run);
        if low.is_some() {
            let log = Log::new([NODES.to_owned(), constrained()]);
            let new = open::open(&rt, "new.adt", &log, &options(2));
            let why = new
                .map(drop)
                .expect_err("the schema is past any new text's allowance");
            assert_eq!(
                "migration 2 is refused: the text spends past this build's limits planning it",
                why.to_string()
            );
        }
        run.answers
    })
}

#[test]
fn every_command_and_call_over_a_schema_past_any_allowance_answers_as_with_no_limit() {
    let got = answers(Some(LOW));
    assert!(got.len() >= 40, "{} steps run", got.len());
    let findings = got.iter().filter(|(what, _)| what.starts_with("verify"));
    let findings: Vec<_> = findings.map(|(_, got)| got.as_str()).collect();
    assert_eq!(vec!["[[]]", "[]"], findings, "what each verification found");
    let refused = got.iter().filter(|(_, got)| got.starts_with("refused"));
    assert_eq!(Vec::<&(String, String)>::new(), refused.collect::<Vec<_>>());
    if every_case() {
        for ((what, got), (_, want)) in got.iter().zip(answers(None)) {
            assert_eq!(want, *got, "{what}");
        }
    }
}

/// A migration of what no query of [`reading`] reads.
const BESIDE: &str = "module app
add type Mark { id: Key marks, prev: Key marks } = Up | Down
add relation marks : Mark key id generate sequence
  index (prev)
add constraint apart = from a in marks, b in marks, c in marks
  where b.id == a.prev and c.id == b.prev and c.prev == a.id select a
";

/// Returns the body of a bundle of `queries` queries, each reading a field of each node often.
fn reading(queries: usize) -> String {
    let query = |q| {
        let term = |k| format!("(if scalar_len(n.name) == {k} then {k} else {q})");
        let terms = (0..12).map(term).collect::<Vec<_>>().join(" + ");
        format!("query q{q} () -> Set I64 = from n in nodes select {terms}\n")
    };
    let each: String = (0..queries).map(query).collect();
    format!("import app\n{each}")
}

/// Contract: what a migration may spend does not depend on the live bundles beside it that read
/// nothing it changes.
#[test]
fn a_migration_at_its_allowance_applies_alike_beside_live_bundles_that_do_not_read_it() {
    let _per_token = SPEND_PER_TOKEN.hold(0);
    once(818, |rt| {
        let db = open::open(&rt, FILE, &Log::new([NODES]), &options(2)).expect("the file is new");
        let hash = hash(&db);
        db.close().expect("the file closes");
        let mut files = 0;
        let mut file = |queries: usize| {
            files += 1;
            let name = format!("beside{files}.adt");
            let text = format!(
                "bundle web-1.0 pins 1 ({hash}) edition \"2026-10\"\n{}",
                reading(queries)
            );
            let bundle = || Registration::bundle(&*text).expect("a bundle file");
            let options = OpenOptions {
                registrations: (queries > 0).then(bundle).into_iter().collect(),
                ..options(2)
            };
            let db = open::open(&rt, &name, &Log::new([NODES]), &options);
            let db = db.expect("the bundle registers");
            db.close().expect("the file closes");
            (name, options)
        };
        // A refused migration leaves the file as it was.
        let applies = |(name, options): &(String, OpenOptions), base: usize| {
            let _base = BASE_SPEND.hold(base);
            let got = open::open(&rt, name, &Log::new([NODES, BESIDE]), options);
            got.map(drop).map_err(|e| e.to_string())
        };
        let mut alone = file(0);
        let (mut refused, mut least) = (0_usize, 1 << 12);
        // The rest an allowance leaves is less than one query costs.
        let rest = if every_case() { 1 } else { 1 << 7 };
        while least - refused > rest {
            let mid = refused.midpoint(least);
            if applies(&alone, mid).is_ok() {
                least = mid;
                alone = file(0);
            } else {
                refused = mid;
            }
        }
        let spent = applies(&alone, refused);
        assert_eq!(Ok(()), applies(&alone, least), "alone at {least}");
        let live: &[usize] = if every_case() { &[1, 2, 4, 16] } else { &[2] };
        for &queries in live {
            let beside = file(queries);
            if every_case() {
                let got = applies(&beside, refused);
                assert_eq!(spent, got, "{queries} queries at {refused}");
            }
            let got = applies(&beside, least);
            assert_eq!(Ok(()), got, "{queries} queries at {least}");
        }
    });
}

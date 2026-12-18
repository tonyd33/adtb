//! Build the database of quarantine tests: users and their identities of three constructors,
//! seeded, and lists churned on real threads.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use adtb_sim::SimRuntime;
use adtb_store::storage::{Pid, Quarantine};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::damage::DataFile;
use adtb_testkit::scratch::Scratch;

use crate::runtime::Runtime;
use crate::{
    CallOptions, CreateOptions, Database, Error, FatalReason, Log, OpenOptions, Registration,
};

use super::{api, open};

pub const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity key id generate sequence
  index (user) in (Google | Apple)
  index (gid) in Google
add type Note = { id: Key notes, about: Key users }
add relation notes : Note key id generate sequence
  index (about)
add type Label = { id: Key tags, owner: Key users }
add relation tags : Label key id generate sequence
  index (owner)
add constraint no_apple_tags =
  from t in tags
  from a in identities.Apple
  where a.user == t.owner
  select t
";

pub const FILE: &str = "quarantine.adt";
pub const API_PAGE: usize = 8192;
pub const DATA: DataFile = DataFile::new(FILE, API_PAGE);
pub const ALL: &str = "from i in identities select i.id";

pub fn reads() -> Registration {
    Registration::new(
        "reads",
        "import app
query by_key (k: Key identities) -> Set (Key identities) =
  from i in identities where i.id == k select i.id
query by_gid (g: Text) -> Set (Key identities) =
  from i in identities.Google where i.gid == g select i.id
query google_of (u: Key users) -> Set Text =
  from i in identities.Google where i.user == u select i.gid
fn every_id () -> Set (Key identities) = from i in identities select i.id
query through_fn () -> Set (Key identities) = every_id()
",
    )
}

pub fn app_db(rt: SimRuntime) -> Database<SimRuntime> {
    let options = OpenOptions {
        registrations: vec![reads()],
        ..open::options(2)
    };
    open::open(&rt, FILE, &Log::new([APP]), &options).expect("the database opens")
}

pub fn seed(db: &Database<SimRuntime>) {
    for i in 1..=6 {
        api::results(
            db,
            &format!(
                r#"insert users {{ id: users.key({i}), name: "n{i}" }}
                   insert identities.EmailPass {{ id: identities.key({}), user: users.key({i}), email: "e{i}" }}
                   insert identities.Google {{ id: identities.key({}), user: users.key({i}), gid: "g{i}" }}
                   insert identities.Apple {{ id: identities.key({}), user: users.key({i}), sub: "a{i}" }}"#,
                i * 10,
                i * 10 + 1,
                i * 10 + 2,
            ),
        );
    }
}

pub fn heap_page(db: &Database<SimRuntime>, relation: &str, ctor: &str) -> Pid {
    let t = db.testing();
    t.pages(t.heap(relation, ctor).unwrap()).unwrap()[0]
}

pub fn quarantined(e: &Error) -> &str {
    match e {
        Error::Fatal {
            reason: FatalReason::Quarantined { what },
        } => what,
        other => panic!("not Quarantined: {other:?}"),
    }
}

pub fn failed_on(db: &Database<SimRuntime>, text: &str) -> String {
    quarantined(&api::failure(db, text)).to_owned()
}

pub fn marks<R: Runtime>(db: &Database<R>) -> BTreeSet<Quarantine> {
    db.testing().probe().marks()
}

pub fn mark_named(db: &Database<SimRuntime>, relation: &str, ctor: &str) -> Quarantine {
    let t = db.testing();
    t.own_mark(t.heap(relation, ctor).unwrap()).unwrap()
}

const LISTS: &str = r"module app
add module app
add type U = { id: Key us, name: Text }
add relation us : U key id generate sequence
add type L = { id: Key ls, s: Text }
add relation ls : L key id generate sequence
  index (s)
";

/// Insert and delete rows of `ls`, by `writer`, and vacuum `ls`, until `stop`. Fail on any error
/// but a serialization failure.
pub fn churn_lists(db: &Database, writer: i64, stop: &AtomicBool) {
    let run = |text: &str| match db.query_text(text, &[], &CallOptions::default()) {
        Ok(_) => {}
        Err(e) if e.is_serialization() => {}
        Err(e) => panic!("{text:.60}: {e:?}"),
    };
    let mut round = 0;
    while !stop.load(Ordering::Relaxed) {
        round += 1;
        let keys = (0..50).map(|i| writer * 1_000_000 + round * 1000 + i);
        let pad = "x".repeat(1500);
        let mut insert = String::new();
        let mut delete = String::new();
        for k in keys {
            insert.push_str(&format!(
                "insert ls {{ id: ls.key({k}), s: \"{k:08}{pad}\" }}\n"
            ));
            delete.push_str(&format!("delete l in ls where key l == ls.key({k})\n"));
        }
        run(&insert);
        run(&delete);
        run("vacuum ls");
    }
}

/// Returns a scratch directory labelled `name`, a runtime on real threads over it and a database
/// of [`LISTS`] in it. The database must not outlive the directory.
pub fn real_lists(name: &str) -> (Scratch, OsRuntime, Database) {
    let dir = Scratch::new("quarantine", name);
    let rt = OsRuntime::new(dir.path(), Backend::Pool { threads: 4 });
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(2),
        ..OpenOptions::default()
    };
    let db = open::open(&rt, "f.adt", &Log::new([LISTS]), &options).unwrap();
    (dir, rt, db)
}

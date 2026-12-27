//! Build the database of verify tests: users with a name index and their identities, seeded,
//! and a simulation that switches threads often.

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process;

use adtb::runtime::Runtime;
use adtb::{CallOptions, Database, Error, FatalReason, Log, OpenOptions};

use crate::{api, open};

pub const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
  index (name)
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text }
  | Google    { gid: Text }
add relation identities : Identity key id generate sequence
  index (user) in Google
  index (user)
add constraint named =
  from u in users
  where scalar_len(u.name) == 0
  select u
";

pub const NAME: &str = "verify.adt";
pub const PAGE_SIZE: usize = 8192;

pub fn seed_app(db: &Database<SimRuntime>) {
    for i in 1..=20 {
        api::results(
            db,
            &format!(
                r#"insert users {{ id: users.key({i}), name: "n{i}" }}
                   insert identities.Google {{ id: identities.key({i}), user: users.key({i}), gid: "g{i}" }}"#
            ),
        );
    }
}

pub fn verified(db: &Database<SimRuntime>, relation: Option<&str>) -> Vec<String> {
    api::printed(db.verify(relation).expect("verify runs"))
}

/// Returns the name of each object quarantined, sorted, as the `Structure` rows of
/// `sys::verify_findings` name it: `the database` alone for a database quarantined whole, which
/// refuses the read. The read is a call, so damage recorded before it is mapped when it ends.
pub fn marked_names<R: Runtime>(db: &Database<R>) -> Vec<String> {
    let text = "from f in sys::verify_findings.Structure select f.where";
    let rows = match db.query_text(text, &[], &CallOptions::default()) {
        Ok(mut found) => api::sorted(found.items.remove(0)),
        Err(Error::Fatal {
            reason: FatalReason::Quarantined { what },
        }) => return vec![what],
        Err(e) => panic!("the findings are read: {e:?}"),
    };
    // The row of a job a mark stopped ends alike, with the job's name and a colon before.
    let named = |row: &String| {
        let name = row.trim_matches('"').strip_suffix(" is quarantined")?;
        (!name.contains(": ")).then(|| name.to_owned())
    };
    rows.iter().filter_map(named).collect()
}

/// Run `body` as the one process of a simulation that switches threads often inside page memory.
#[inline]
pub fn stressed(seed: u64, body: impl FnOnce(SimRuntime)) {
    stressed_boxed(seed, Box::new(body));
}

fn stressed_boxed(seed: u64, body: Box<dyn FnOnce(SimRuntime) + '_>) {
    let config = Config {
        switch_rate: 0.3,
        ..Config::default()
    };
    let mut sim = Sim::new(seed, config);
    process::run(&mut sim, body);
}

/// Open the database over a pool small enough that the checks of a run read from the file.
pub fn stressed_db(rt: SimRuntime) -> Database<SimRuntime> {
    let options = OpenOptions {
        pool_bytes: Some(64 * PAGE_SIZE as u64),
        ..open::options(2)
    };
    open::open(&rt, NAME, &Log::new([APP]), &options).expect("the database opens")
}

pub fn run_text(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}`: {e}"));
}

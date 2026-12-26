//! Build the database of verify tests: users with a name index and their identities, seeded,
//! and a simulation that switches threads often.

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process;

use adtb::{CallOptions, Database, Log, OpenOptions};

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

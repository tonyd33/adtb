//! Commands of ad hoc text run in process: explain among the items of a text.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::once;

use adtb::{Database, Log};
use adtb_sim::SimRuntime;

use adtb_simkit::open::options;
use api::{printed, results};

const SCHEMA: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity key id generate sequence
  unique (user) in Google
  index (user) in Google
  index (user)
";

fn with_db<T>(body: impl FnOnce(&Database<SimRuntime>) -> T) -> T {
    once(0, |rt| {
        let db = open::open(&rt, "commands.adt", &Log::new([SCHEMA]), &options(2))
            .expect("the database opens");
        results(
            &db,
            r#"insert users { id: users.key(1), name: "ann" }
               insert users { id: users.key(2), name: "bo" }
               insert identities.EmailPass { id: identities.key(1), user: users.key(1), email: "a@x" }
               insert identities.Google { id: identities.key(2), user: users.key(2), gid: "g-bo" }"#,
        );
        body(&db)
    })
}

#[test]
fn explain_results_take_their_place_among_the_items() {
    with_db(|db| {
        let out = results(
            db,
            r"(count(u for u in users))
              explain from u in users select u.name
              (count(i for i in identities))",
        );
        assert_eq!(3, out.len());
        let shown: Vec<Vec<String>> = out.into_iter().map(printed).collect();
        assert_eq!(vec!["2".to_owned()], shown[0]);
        assert!(shown[1][0].contains("Scan users.User"), "{:?}", shown[1]);
        assert_eq!(vec!["2".to_owned()], shown[2]);
    });
}

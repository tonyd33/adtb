//! The search for logical damage verify misses: generated writes over relations with a unique, a
//! reference and a constraint, then one fault planted beneath the engine. Verify reports a
//! dropped index entry as `Missing`, an entry naming no row as `Orphan`, and a row the constraint
//! denies, a second row under a key or a unique and a reference to an absent row as `Violation`,
//! each naming its object, and nothing else.

use std::collections::BTreeMap;

use adtb::key::{Entry, Tid, Value};
use adtb::testing::{Object, Plant};
use adtb::{Database, Log};
use adtb_sim::SimRuntime;
use adtb_simkit::{api, open};
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::{Rng, process};

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
  unique (name)
add type Post = { id: Key posts, author: Key users, title: Text }
add relation posts : Post key id generate sequence
add constraint titled =
  from p in posts
  where scalar_len(p.title) == 0
  select p
";

const FILE: &str = "logical.adt";

/// The seeds of the search, each planting the fault its number picks.
const SEEDS: std::ops::Range<u64> = 0..36;

/// The cases each fault reaches at least: the seeds over the faults, rounded down.
const FLOOR: usize = 3;

/// The writes a case makes before its plant.
const WRITES: usize = 30;

/// An index the search plants in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Ix {
    UsersKey,
    UsersName,
    PostsKey,
    PostsAuthor,
}

const IXS: [Ix; 4] = [Ix::UsersKey, Ix::UsersName, Ix::PostsKey, Ix::PostsAuthor];

impl Ix {
    fn relation(self) -> &'static str {
        match self {
            Ix::UsersKey | Ix::UsersName => "users",
            Ix::PostsKey | Ix::PostsAuthor => "posts",
        }
    }

    fn ctor(self) -> &'static str {
        match self {
            Ix::UsersKey | Ix::UsersName => "User",
            Ix::PostsKey | Ix::PostsAuthor => "Post",
        }
    }

    fn clause(self) -> &'static str {
        match self {
            Ix::UsersKey | Ix::PostsKey => "key id",
            Ix::UsersName => "unique (name)",
            Ix::PostsAuthor => "index (author) in Post",
        }
    }

    /// Returns the key index of the index's relation.
    fn keyed(self) -> Ix {
        match self {
            Ix::UsersKey | Ix::UsersName => Ix::UsersKey,
            Ix::PostsKey | Ix::PostsAuthor => Ix::PostsKey,
        }
    }

    fn object(self, db: &Database<SimRuntime>) -> Object {
        let relation = format!("app::{}", self.relation());
        db.testing()
            .index(&relation, self.clause())
            .unwrap_or_else(|| panic!("{self:?} exists"))
    }

    /// Returns the key `row` has in the index.
    fn key(self, row: &Row) -> Value {
        match (self, row) {
            (Ix::UsersKey, Row::User { id, .. }) | (Ix::PostsKey, Row::Post { id, .. }) => {
                Value::I64(*id)
            }
            (Ix::UsersName, Row::User { name, .. }) => Value::Text(name.clone()),
            (Ix::PostsAuthor, Row::Post { author, .. }) => Value::I64(*author),
            _ => panic!("{row:?} is not in {self:?}"),
        }
    }

    /// Returns the constructor the index holds its entries under.
    fn ctor_id(self, db: &Database<SimRuntime>) -> adtb::key::CtorId {
        let ctors = db.testing().ctors(self.object(db)).expect("its ctors");
        assert_eq!(1, ctors.len(), "{self:?} ranges over one constructor");
        ctors.into_iter().next().expect("one")
    }
}

/// A live row of the model.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    User { id: i64, name: String },
    Post { id: i64, author: i64, title: String },
}

impl Row {
    fn id(&self) -> i64 {
        match self {
            Row::User { id, .. } | Row::Post { id, .. } => *id,
        }
    }
}

/// The rows the writes left, by relation and key.
#[derive(Default)]
struct Model {
    users: BTreeMap<i64, String>,
    posts: BTreeMap<i64, (i64, String)>,
    next: i64,
}

impl Model {
    fn rows(&self, ix: Ix) -> Vec<Row> {
        match ix.relation() {
            "users" => (self.users.iter())
                .map(|(id, name)| Row::User {
                    id: *id,
                    name: name.clone(),
                })
                .collect(),
            _ => (self.posts.iter())
                .map(|(id, (author, title))| Row::Post {
                    id: *id,
                    author: *author,
                    title: title.clone(),
                })
                .collect(),
        }
    }

    /// Make one generated write on `db` and in the model: an insert, update or delete of a user
    /// or a post, or a vacuum of both relations.
    fn write(&mut self, db: &Database<SimRuntime>, rng: &mut Rng) {
        self.next += 1;
        let n = self.next;
        let users: Vec<i64> = self.users.keys().copied().collect();
        let posts: Vec<i64> = self.posts.keys().copied().collect();
        let unreferenced: Vec<i64> = (users.iter().copied())
            .filter(|u| self.posts.values().all(|(a, _)| a != u))
            .collect();
        let text = match rng.below(8) {
            0 | 1 => {
                self.users.insert(n, format!("n{n}"));
                format!(r#"insert users {{ id: users.key({n}), name: "n{n}" }}"#)
            }
            2 if !users.is_empty() => {
                let u = *rng.pick(&users);
                self.users.insert(u, format!("m{n}"));
                format!(
                    r#"update u in users where key u == users.key({u}) set {{ u with name: "m{n}" }}"#
                )
            }
            3 if !unreferenced.is_empty() => {
                let u = *rng.pick(&unreferenced);
                self.users.remove(&u);
                format!("delete u in users where key u == users.key({u})")
            }
            4 | 5 if !users.is_empty() => {
                let a = *rng.pick(&users);
                self.posts.insert(n, (a, format!("t{n}")));
                format!(
                    r#"insert posts {{ id: posts.key({n}), author: users.key({a}), title: "t{n}" }}"#
                )
            }
            6 if !posts.is_empty() => {
                let (p, a) = (*rng.pick(&posts), *rng.pick(&users));
                self.posts.insert(p, (a, format!("r{n}")));
                format!(
                    r#"update p in posts where key p == posts.key({p}) set {{ p with author: users.key({a}), title: "r{n}" }}"#
                )
            }
            7 if !posts.is_empty() => {
                let p = *rng.pick(&posts);
                self.posts.remove(&p);
                format!("delete p in posts where key p == posts.key({p})")
            }
            _ => "vacuum users\nvacuum posts".to_owned(),
        };
        api::results(db, &text);
    }
}

impl Model {
    /// Insert a user and a post where the writes left none.
    fn fill(&mut self, db: &Database<SimRuntime>) {
        if self.users.is_empty() {
            self.next += 1;
            let n = self.next;
            self.users.insert(n, format!("n{n}"));
            api::results(
                db,
                &format!(r#"insert users {{ id: users.key({n}), name: "n{n}" }}"#),
            );
        }
        if self.posts.is_empty() {
            self.next += 1;
            let (n, a) = (self.next, *self.users.keys().next().expect("a user"));
            self.posts.insert(n, (a, format!("t{n}")));
            api::results(
                db,
                &format!(
                    r#"insert posts {{ id: posts.key({n}), author: users.key({a}), title: "t{n}" }}"#
                ),
            );
        }
    }
}

/// A fault the search plants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fault {
    /// A live row's entry dropped from an index.
    Missing(Ix),
    /// An entry naming a slot that holds no row, added to an index.
    Orphan(Ix),
    /// A row the constraint denies, with every entry it needs, committed beneath the check.
    Violation,
    /// A user holding a live user's key, with every entry it needs.
    DuplicateKey,
    /// A user holding a live user's name, with every entry it needs.
    DuplicateName,
    /// A post whose author no user holds, with every entry it needs.
    Dangling,
}

/// Returns each finding of the last run as its constructor and the names of what it names, and
/// the count of every finding but those naming an object quarantined.
fn findings(db: &Database<SimRuntime>) -> (Vec<String>, String) {
    let mut named = api::query(
        db,
        r#"from f in sys::verify_findings.Missing, r in catalog::relations, c in catalog::constructors, i in catalog::indexes
           where r.id == f.relation and c.id == f.ctor and i.id == f.index
           select "Missing " ++ r.name ++ " " ++ c.name ++ " " ++ i.clause"#,
    );
    named.extend(api::query(
        db,
        r#"from f in sys::verify_findings.Orphan, r in catalog::relations, c in catalog::constructors, i in catalog::indexes
           where i.id == f.index and r.id == i.relation and c.id == f.ctor
           select "Orphan " ++ r.name ++ " " ++ c.name ++ " " ++ i.clause"#,
    ));
    named.extend(api::query(
        db,
        r#"from f in sys::verify_findings.Violation, k in catalog::constraints
           where k.id == f.constraint
           select "Violation " ++ k.module ++ "::" ++ k.name ++ " " ++ f.witness"#,
    ));
    let all = api::printed(api::result(db, "from f in sys::verify_findings select f"));
    let marked = |r: &&String| r.starts_with("Structure {") && r.ends_with(" is quarantined\" }");
    (
        named,
        (all.len() - all.iter().filter(marked).count()).to_string(),
    )
}

/// Plant `fault` among the rows of `model`, which holds a user and a post.
/// Returns the one finding verify must report, as [`findings`] prints it.
fn plant(db: &Database<SimRuntime>, model: &Model, fault: Fault, rng: &mut Rng) -> String {
    let t = db.testing();
    match fault {
        Fault::Missing(ix) => {
            let row = rng.pick(&model.rows(ix)).clone();
            for entry in row_entries(db, ix, &row) {
                t.plant(Plant::DropEntry {
                    index: ix.object(db),
                    entry,
                })
                .unwrap_or_else(|e| panic!("{ix:?} drops an entry of {row:?}: {e:?}"));
            }
            format!(
                "\"Missing {} {} {}\"",
                ix.relation(),
                ix.ctor(),
                ix.clause()
            )
        }
        Fault::Orphan(ix) => {
            let heap = t
                .heap(&format!("app::{}", ix.relation()), ix.ctor())
                .expect("the heap exists");
            let page = t.pages(heap).expect("the heap's pages")[0];
            let key = match ix {
                Ix::UsersKey | Ix::PostsKey | Ix::PostsAuthor => Value::I64(1_000_000),
                Ix::UsersName => Value::Text("nobody".into()),
            };
            let entry = Entry {
                key: vec![key],
                ctor: ix.ctor_id(db),
                tid: Tid::new(page.get(), 400).expect("a slot"),
            };
            t.plant(Plant::AddEntry {
                index: ix.object(db),
                entry,
            })
            .unwrap_or_else(|e| panic!("{ix:?} takes an orphan: {e:?}"));
            format!("\"Orphan {} {} {}\"", ix.relation(), ix.ctor(), ix.clause())
        }
        Fault::Violation => {
            let id = 2_000_000;
            let author = *rng.pick(&model.users.keys().copied().collect::<Vec<_>>());
            insert(
                db,
                &Row::Post {
                    id,
                    author,
                    title: String::new(),
                },
            );
            format!(
                r#""Violation app::titled Post {{ id: posts.key({id}), author: users.key({author}), title: \"\" }}""#
            )
        }
        Fault::DuplicateKey | Fault::DuplicateName | Fault::Dangling => {
            plant_row(db, model, fault, rng)
        }
    }
}

/// Plant `fault`, a row a key, a unique or a reference denies, among the rows of `model`.
/// Returns the one finding verify must report, as [`findings`] prints it.
fn plant_row(db: &Database<SimRuntime>, model: &Model, fault: Fault, rng: &mut Rng) -> String {
    match fault {
        Fault::DuplicateKey => {
            let (&id, name) = rng.pick(&model.users.iter().collect::<Vec<_>>()).to_owned();
            let least = "a".to_owned();
            assert!(least < *name, "the planted row sorts first");
            insert(
                db,
                &Row::User {
                    id,
                    name: least.clone(),
                },
            );
            format!(
                r#""Violation app::users.key User {{ id: users.key({id}), name: \"{least}\" }}""#
            )
        }
        Fault::DuplicateName => {
            let (&id, name) = rng.pick(&model.users.iter().collect::<Vec<_>>()).to_owned();
            let planted = 3_000_000;
            assert!(id < planted, "the live row sorts first");
            insert(
                db,
                &Row::User {
                    id: planted,
                    name: name.clone(),
                },
            );
            format!(
                r#""Violation app::users.unique(name) User {{ id: users.key({id}), name: \"{name}\" }}""#
            )
        }
        Fault::Dangling => {
            let (id, author) = (4_000_000, 5_000_000);
            assert!(
                !model.users.contains_key(&author),
                "no user holds the author"
            );
            insert(
                db,
                &Row::Post {
                    id,
                    author,
                    title: "dangling".into(),
                },
            );
            format!(
                r#""Violation app::posts.Post.author Post {{ id: posts.key({id}), author: users.key({author}), title: \"dangling\" }}""#
            )
        }
        Fault::Missing(_) | Fault::Orphan(_) | Fault::Violation => {
            panic!("{fault:?} plants no row")
        }
    }
}

/// Commit `row` beneath the engine's checks, with an entry under its key in each index of its
/// relation.
fn insert(db: &Database<SimRuntime>, row: &Row) {
    let t = db.testing();
    let (relation, ctor, values, ixs) = match row {
        Row::User { id, name } => (
            "app::users",
            "User",
            vec![Value::I64(*id), Value::Text(name.clone())],
            [Ix::UsersKey, Ix::UsersName],
        ),
        Row::Post { id, author, title } => (
            "app::posts",
            "Post",
            vec![
                Value::I64(*id),
                Value::I64(*author),
                Value::Text(title.clone()),
            ],
            [Ix::PostsKey, Ix::PostsAuthor],
        ),
    };
    let heap = t.heap(relation, ctor).expect("the heap exists");
    let tids = t
        .plant(Plant::Insert {
            heap,
            rows: vec![values],
        })
        .expect("the row commits")
        .tids()
        .expect("an insert answers its tids");
    for ix in ixs {
        let entry = Entry {
            key: vec![ix.key(row)],
            ctor: ix.ctor_id(db),
            tid: tids[0],
        };
        t.plant(Plant::AddEntry {
            index: ix.object(db),
            entry,
        })
        .unwrap_or_else(|e| panic!("{ix:?} takes {row:?}: {e:?}"));
    }
}

/// Returns each entry of `ix` holding `row`'s key and naming a version of `row`: every version
/// the key index names under its key, the live one among them.
fn row_entries(db: &Database<SimRuntime>, ix: Ix, row: &Row) -> Vec<Entry> {
    let t = db.testing();
    let versions: Vec<Tid> = (t.entries(ix.keyed().object(db), &[Value::I64(row.id())]))
        .unwrap_or_else(|e| panic!("the key index probes {row:?}: {e:?}"))
        .into_iter()
        .map(|e| e.tid)
        .collect();
    let entries: Vec<Entry> = (t.entries(ix.object(db), &[ix.key(row)]))
        .unwrap_or_else(|e| panic!("{ix:?} probes {row:?}: {e:?}"))
        .into_iter()
        .filter(|e| versions.contains(&e.tid))
        .collect();
    assert!(!entries.is_empty(), "{ix:?} holds an entry of {row:?}");
    entries
}

/// Each seed makes generated writes, plants one fault and runs verify over the whole database,
/// which reports exactly the finding the fault states, naming its relation, constructor and
/// index, or its constraint and the least row it denies. Each fault of each index is reached.
#[test]
fn verify_reports_each_planted_logical_fault_as_its_finding_naming_its_object() {
    let faults: Vec<Fault> = (IXS.iter())
        .flat_map(|ix| [Fault::Missing(*ix), Fault::Orphan(*ix)])
        .chain([
            Fault::Violation,
            Fault::DuplicateKey,
            Fault::DuplicateName,
            Fault::Dangling,
        ])
        .collect();
    let mut reached: BTreeMap<Fault, usize> = BTreeMap::new();
    for seed in sweep(SEEDS) {
        let fault = faults[seed as usize % faults.len()];
        process::once(seed, |rt| {
            let db = Database::open_in(rt, FILE, &Log::new([APP]), &open::options(2))
                .expect("the database opens");
            let mut rng = Rng::new(seed);
            let mut model = Model::default();
            for _ in 0..WRITES {
                model.write(&db, &mut rng);
            }
            model.fill(&db);
            let clean = api::printed(db.verify(None).expect("verify runs"));
            assert_eq!(Vec::<String>::new(), clean, "seed {seed}: before the plant");
            let expected = plant(&db, &model, fault, &mut rng);
            let got = api::printed(db.verify(None).expect("verify runs"));
            assert_eq!(
                (vec![expected], "1".to_owned()),
                findings(&db),
                "seed {seed}, {fault:?}: verify reports {got:?}"
            );
        });
        *reached.entry(fault).or_default() += 1;
    }
    for fault in &faults {
        let count = reached.get(fault).copied().unwrap_or(0);
        assert_reached(&format!("{fault:?}"), count, FLOOR);
    }
}

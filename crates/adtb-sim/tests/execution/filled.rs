//! The planner's fixture beside rows of its relations, which the reference interpreter evaluates
//! its texts over.

use std::ops::Deref;

use adtb_exec::plan::{Catalog, fixture};
use adtb_lang::schema::Committed;
use adtb_reference::{Database, Interpreter, R, Value};
use adtb_testkit::uuid;

pub(crate) struct Fixture {
    planner: fixture::Fixture,
    pub(crate) db: Database,
}

impl Deref for Fixture {
    type Target = fixture::Fixture;

    fn deref(&self) -> &fixture::Fixture {
        &self.planner
    }
}

impl Fixture {
    pub(crate) fn new(src: &str) -> Fixture {
        Fixture::of(fixture::Fixture::new(src))
    }

    /// Returns `planner` with no row.
    fn of(planner: fixture::Fixture) -> Fixture {
        Fixture {
            planner,
            db: Database::new(),
        }
    }

    /// Returns the fixture of this one's declarations over `schema`, planned by `catalog`,
    /// holding `db`.
    pub(crate) fn rebound(&self, schema: Committed, catalog: Catalog, db: Database) -> Fixture {
        Fixture {
            planner: self.planner.rebound(schema, catalog),
            db,
        }
    }

    /// Returns the value of `text` over `params`, each given as name, type and value.
    pub(crate) fn reference(&self, text: &str, params: &[(&str, &str, Value)]) -> R<Value> {
        let types: Vec<(&str, &str)> = params.iter().map(|(n, t, _)| (*n, *t)).collect();
        let (n, t) = self.normal(text, &types);
        let bound: Vec<_> = params
            .iter()
            .map(|(name, _, v)| (n.params()[*name], v.clone()))
            .collect();
        Interpreter::new(self.schema(), self.program(), &self.db).eval(n.terms(), t, &bound)
    }

    /// Add to relation `rel` the rows the set expression `rows` denotes over `params`.
    pub(crate) fn rows(&mut self, rel: &str, rows: &str, params: &[(&str, &str, Value)]) {
        let r = self.rel(rel);
        let Ok(Value::Set(s)) = self.reference(rows, params) else {
            panic!("`{rows}` is not a set")
        };
        for row in s {
            let c = row.tag().expect("a row is a constructor value");
            self.db.entry((r, c)).or_default().insert(row);
        }
    }
}

/// Returns the planner's running fixture with rows of each relation.
pub(crate) fn running() -> Fixture {
    let mut f = Fixture::of(fixture::running());
    let times: Vec<(&str, &str, Value)> = (1..=5)
        .map(|i| {
            (
                ["t1", "t2", "t3", "t4", "t5"][i - 1],
                "Instant",
                Value::Instant(10 * i as i64),
            )
        })
        .collect();
    f.rows(
        "users",
        r#"[User { id: users.key(1), name: "ann" },
            User { id: users.key(2), name: "bo" },
            User { id: users.key(3), name: "cy" }]"#,
        &[],
    );
    f.rows(
        "identities",
        &format!(
            r#"[EmailPass {{ id: {}, user: users.key(1), email: "ann@example.com", hash: bytes("h1") }},
                Google {{ id: {}, user: users.key(1), gid: "g-ann" }},
                Google {{ id: {}, user: users.key(2), gid: "root" }},
                Apple {{ id: {}, user: users.key(2), sub: "a-bo" }}]"#,
            uuid(1),
            uuid(2),
            uuid(3),
            uuid(4)
        ),
        &[],
    );
    f.rows(
        "posts",
        r#"[Post { id: posts.key(1), author: users.key(1), created_at: t1, title: "hello" },
            Post { id: posts.key(2), author: users.key(1), created_at: t2, title: "again" },
            Post { id: posts.key(3), author: users.key(2), created_at: t3, title: "bo's" },
            Post { id: posts.key(4), author: users.key(1), created_at: t4, title: "fourth" },
            Post { id: posts.key(5), author: users.key(1), created_at: t5, title: "fifth" }]"#,
        &times,
    );
    f.rows(
        "phones",
        r"[Phone { id: phones.key(1), owner: users.key(1), seen: t1 },
            Phone { id: phones.key(2), owner: users.key(1), seen: t2 }]",
        &times,
    );
    f.rows(
        "sessions",
        r"[Session { id: sessions.key(1), owner: Some { value: users.key(1) } },
            Session { id: sessions.key(2), owner: None }]",
        &[],
    );
    f.rows(
        "follows",
        r"[Follow { src: users.key(1), dst: users.key(2) },
            Follow { src: users.key(2), dst: users.key(3) },
            Follow { src: users.key(3), dst: users.key(2) }]",
        &[],
    );
    f.rows(
        "orders",
        r"[Order { id: orders.key(1), user: users.key(1), total: 100, qty: 2 },
            Order { id: orders.key(2), user: users.key(1), total: 100, qty: 0 },
            Order { id: orders.key(3), user: users.key(2), total: 30, qty: 3 },
            Order { id: orders.key(4), user: users.key(1), total: 50, qty: 5 }]",
        &[],
    );
    f
}

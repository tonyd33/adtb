//! Contract: a nondeterministic host function is called once for each element of the set its call
//! ranges over, and where a group whose value calls it is read, once for each binding of the group.
//! The calls each text's meaning makes are written beside it. Each call returns a value of its
//! own, so rows that hold two are two.

use std::sync::{Arc, Mutex};

use adtb::batch::{self, Batch, BatchBuilder, Type};
use adtb::key::{Scalar, Value as Stored};
use adtb::test_world::open;
use adtb::{CallOptions, Database, Determinism, HostFns, Log, OpenOptions};
use adtb_sim::SimRuntime;
use adtb_testkit::process::once;

const SCHEMA: &str = r#"module app
add module app
add type U = { id: I64, g: I64 }
add relation us : U key id
add type N = { k: I64, t: I64 }
add relation ns : N key k
add type P = { id: Key ps, t: I64, d: Decimal 2 }
add relation ps : P key id generate sequence
define fn tick (n: I64) -> I64 = host "tick" version "1.0"
define fn ticked (n: I64) -> I64 = 1 * tick(n)
define fn both (n: I64) -> I64 = n + n
define fn unused (n: I64) -> I64 = 7
define fn ticks () -> Set I64 = from u in us select tick(u.g)
define fn gs () -> Set I64 = from u in us select u.g
define fn mapped (f: I64 -> I64) -> Set I64 = from g in gs() select f(g)
"#;

/// A query, the argument of each call its meaning makes, in order, and how many rows it gives.
const QUERIES: &[(&str, &[i64], usize)] = &[
    ("from u in us select tick(u.id)", &[1, 2, 3], 3),
    ("from u in us select tick(u.g)", &[1, 1, 2], 3),
    (
        "from g in (from u in us select u.g) select tick(g)",
        &[1, 2],
        2,
    ),
    (
        "from u in us where tick(u.id) > 0 select u.id",
        &[1, 2, 3],
        3,
    ),
    (
        "from u in us where u.id == 2 and tick(u.id) > 0 select u.id",
        &[2],
        1,
    ),
    (
        "from u in us where tick(u.id) > 0 and u.id == 2 select u.id",
        &[1, 2, 3],
        1,
    ),
    (
        "from u in us where u.id == 2 or tick(u.id) > 0 select u.id",
        &[1, 3],
        3,
    ),
    (
        "from u in us, v in us where tick(u.id) > 0 select { a: u.id, b: v.id }",
        &[1, 1, 1, 2, 2, 2, 3, 3, 3],
        9,
    ),
    (
        "from u in us where tick(u.id) > 0 from v in us select { a: u.id, b: v.id }",
        &[1, 2, 3],
        9,
    ),
    (
        "from u in us, t in [tick(u.id)], v in us select { a: t, b: v.id }",
        &[1, 2, 3],
        9,
    ),
    ("from u in us select both(tick(u.id))", &[1, 2, 3], 3),
    ("from u in us select unused(tick(u.id))", &[1, 2, 3], 1),
    (
        "from u in us select { a: tick(u.id), b: tick(u.id) }",
        &[1, 1, 2, 2, 3, 3],
        3,
    ),
    (
        "from u in us select if u.id == 1 then tick(u.id) else 0",
        &[1],
        2,
    ),
    (
        "from u in us select match u.id | 1 -> 5 | n if tick(n) > 0 -> n | _ -> 9",
        &[2, 3],
        3,
    ),
    (
        "top 1 by (key u) (from u in us where tick(u.id) > 0 select u)",
        &[1, 2, 3],
        1,
    ),
    (
        "top 2 by (tick(u.id), key u) (from u in us select u)",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us where tick(u.id) > 0 select u order by u.id take 1",
        &[1, 2, 3],
        1,
    ),
    (
        "from u in us select { u: u.id, t: tick(u.id) } order by u.id",
        &[1, 2, 3],
        3,
    ),
    (
        "from u in us group u by tick(u.g) into g select g.key",
        &[1, 1, 2],
        3,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select { k: g.key, m: max(x for x in g), n: min(x for x in g) }",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select g.key",
        &[],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g where g.key == 1 select { m: max(x for x in g), n: min(x for x in g) }",
        &[1, 2],
        1,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select if g.key == 1 then max(x for x in g) - min(x for x in g) else 0",
        &[1, 2],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select if g.key == 1 then 0 else max(x for x in g) - min(x for x in g)",
        &[3],
        1,
    ),
    (
        "from u in us group tick(u.id) by u.g into g from v in us select max(x for x in g) + v.id * 0",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g from v in us where v.id == g.key select { m: max(x for x in g), v: v.id }",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g where max(x for x in g) > 0 select { n: min(x for x in g), k: count(x for x in g) }",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select { k: g.key, m: max(x for x in g), n: min(x for x in g) } order by g.key",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select { k: g.key, e: exists x in g where x < min(y for y in g) }",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us group tick(u.id) by u.g into g select match g.key | 1 -> [min(x for x in g), max(x for x in g)] | _ -> [0]",
        &[1, 2],
        2,
    ),
    (
        "from u in us group 10 / (tick(u.id) * 0) by u.g into g select g.key",
        &[],
        2,
    ),
    ("count(tick(u.id) for u in us)", &[1, 2, 3], 1),
    ("count(t for t in ticks())", &[1, 1, 2], 1),
    ("{ a: ticks(), b: ticks() }", &[1, 1, 1, 1, 2, 2], 1),
    (
        "(from t in ticks() select 1) union (from t in ticks() select 2)",
        &[1, 1, 1, 1, 2, 2],
        2,
    ),
    ("exists u in us where tick(u.id) > 0", &[1, 2, 3], 1),
    (
        "from u in us where exists v in us where v.g == u.g and tick(v.id) > 0 select u.id",
        &[1, 1, 2, 2, 3],
        3,
    ),
    (
        "fix r = (from u in us where u.id == 1 select tick(u.id)) union (from x in r where x < 0 select x) in r",
        &[1],
        1,
    ),
    ("try tick(4)", &[4], 1),
    (
        "from t in [tick(5)] from u in us select { t: t, u: u.id }",
        &[5],
        3,
    ),
    ("from x in [1, 1, 2] select tick(x)", &[1, 2], 2),
    (
        "from u in (from v in us select { g: v.g }) select tick(u.g)",
        &[1, 2],
        2,
    ),
    (
        "from p in (from u in us, v in us select { a: u.g, b: v.g }) select tick(p.a)",
        &[1, 1, 2, 2],
        4,
    ),
    (
        "from g in ((from u in us select u.g) union (from v in us select v.id)) select tick(g)",
        &[1, 2, 3],
        3,
    ),
    (
        "count(1 for s in (from g in (from u in us select u.g) select tick(g)))",
        &[1, 2],
        1,
    ),
    ("from x in mapped(fn n -> tick(n)) select x", &[1, 2], 2),
    ("from x in mapped(tick) select x", &[1, 2], 2),
    ("from x in mapped(fn n -> n) select x", &[], 2),
    (
        "from u in (from v in us where v.g == 1 select v) select tick(u.id)",
        &[1, 2],
        2,
    ),
    (
        "from g in (if count(u for u in us) == 3 then (from u in us select u.g) else [9]) select tick(g)",
        &[1, 2],
        2,
    ),
    (
        "from g in (from u in us select u.g) from h in (from u in us select u.g) select tick(g * 10 + h)",
        &[11, 12, 21, 22],
        4,
    ),
    (
        "from g in (from u in us select u.g), u in us where u.id == g select tick(u.id)",
        &[1, 2],
        2,
    ),
    (
        "from g in (from u in us select u.g) where tick(g) > 0 select g",
        &[1, 2],
        2,
    ),
    ("from g in gs() select tick(g)", &[1, 2], 2),
    ("exists g in gs() where tick(g) < 0", &[1, 2], 1),
    ("max(tick(g) for g in gs())", &[1, 2], 1),
    (
        "from u in us group ticked(u.id) by u.g into g select { a: count(x for x in g), b: [g], c: exists x in g where x < 0 }",
        &[1, 2, 3],
        2,
    ),
    (
        "from u in us, v in us where u.g == v.g group tick(u.id * 10 + v.id) by u.g into g where max(x for x in g) > 0 select { a: max(x for x in g), b: g.key }",
        &[11, 12, 21, 22, 33],
        2,
    ),
    (
        "from k in (from u in us group tick(u.id) by u.g into g select max(x for x in g)) select k",
        &[1, 2, 3],
        2,
    ),
    (
        "transact let s = from u in us select u.g return (from g in s select tick(g))",
        &[1, 2],
        2,
    ),
    (
        "from u in us, g in gs() where g == u.id select tick(g)",
        &[1, 2],
        2,
    ),
    (
        "from u in us select { u: u.id, s: (from g in gs() where g < u.id select tick(g)) }",
        &[1, 1, 2],
        3,
    ),
];

/// A write, the argument of each call its meaning makes, in order, a query and how many rows that
/// gives after it.
const WRITES: &[(&str, &[i64], &str, usize)] = &[
    (
        "insert ns from (from u in us select { k: u.id, t: tick(u.id) })",
        &[1, 2, 3],
        "ns",
        3,
    ),
    (
        "insert ns from (from u in us select { k: u.id, t: tick(u.id) }) unless conflict on key else update old set N { old with t: 0 }",
        &[1, 2, 3],
        "from n in ns where n.t == 0 select n",
        3,
    ),
    (
        "insert ns from (from u in us select { k: u.id, t: 1 }) unless conflict on key else update old set N { old with t: tick(new.k) }",
        &[1, 2, 3],
        "from n in ns where n.t > 1000 select n",
        3,
    ),
    (
        "insert ns from (from x in [1, 9] select { k: x, t: 1 }) unless conflict on key else update old set N { old with t: tick(new.k) }",
        &[1],
        "ns",
        4,
    ),
    (
        "update n in ns where tick(n.k) > 0 set N { n with t: 2 }",
        &[1, 2, 3, 9],
        "from n in ns where n.t == 2 select n",
        4,
    ),
    (
        "update n in ns set N { n with t: tick(5) }",
        &[5, 5, 5, 5],
        "from n in ns where n.t > 1000 select n.t",
        4,
    ),
    (
        "transact let t = tick(6) update n in ns set N { n with t: t } insert ps { t: t, d: 1.00 }",
        &[6],
        "from n in ns, p in ps where p.t == n.t select n",
        4,
    ),
    (
        "transact let s = from u in us select tick(u.g) insert ps from (from x in s select { t: x, d: 2.00 }) insert ps from (from x in s select { t: x, d: 3.00 })",
        &[1, 1, 2],
        "from p in ps, q in ps where p.d == 2.00 and q.d == 3.00 and p.t == q.t select p",
        3,
    ),
    (
        "temp relation tt : { a: I64, b: I64 }\ninsert tt from (from u in us select { a: u.g, b: tick(u.id) })\ninsert ps from (from x in tt select { t: x.b, d: 4.00 })",
        &[1, 2, 3],
        "from p in ps where p.d == 4.00 select p",
        3,
    ),
    (
        "delete p in ps where tick(1) > 0 and p.d == 4.00",
        &[1; 10],
        "from p in ps where p.d == 4.00 select p",
        0,
    ),
    (
        "(delete p in ps where p.d == 3.00, insert ps { t: tick(3), d: 5.00 })",
        &[3],
        "from p in ps where p.d == 5.00 select p",
        1,
    ),
    (
        "if tick(1) > 0 then insert ps { t: tick(2), d: 6.00 } else insert ps { t: tick(3), d: 6.00 }",
        &[1, 2],
        "from p in ps where p.d == 6.00 select p",
        1,
    ),
    (
        "insert ps from (from g in (from u in us select u.g) select { t: tick(g), d: 7.00 })",
        &[1, 2],
        "from p in ps where p.d == 7.00 select p",
        2,
    ),
    (
        "insert ps from (from u in us select { t: u.g, d: 8.00 })",
        &[],
        "from p in ps where p.d == 8.00 select p",
        2,
    ),
    (
        "insert ps from (from u in us select { t: tick(u.g) * 0, d: 9.00 })",
        &[1, 1, 2],
        "from p in ps where p.d == 9.00 select p",
        1,
    ),
    (
        "transact let s = from u in us select u.g insert ps from (from g in s select { t: tick(g), d: 7.50 })",
        &[1, 2],
        "from p in ps where p.d == 7.50 select p",
        2,
    ),
];

type Called = Arc<Mutex<Vec<i64>>>;

/// Returns the options whose `tick` adds its argument to `called` and returns a number over 1000
/// it returned to no call before.
fn ticking(called: Called) -> OpenOptions {
    let mut last = 1000;
    let last = Mutex::new(move || {
        last += 1;
        last
    });
    let mut fns = HostFns::new();
    fns.register("tick", "1.0", Determinism::Volatile, move |b: &Batch| {
        let mut out = BatchBuilder::new(batch::Schema::new(vec![Type::Scalar(Scalar::I64)]));
        for i in 0..b.len() {
            let Stored::I64(n) = b.value(0, i) else {
                panic!("an integer argument");
            };
            called.lock().unwrap().push(n);
            out.push_row(&[Stored::I64((last.lock().unwrap())())])
                .expect("a test row fits a batch");
        }
        Ok(out.finish())
    });
    OpenOptions {
        host_fns: fns,
        ..open::options(2)
    }
}

fn rows(db: &Database<SimRuntime>, text: &str) -> usize {
    let results = db
        .query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}` is refused: {e}"));
    let mut n = 0;
    for row in results.items.into_iter().flatten() {
        row.unwrap_or_else(|e| panic!("`{text}` fails: {e}"));
        n += 1;
    }
    n
}

#[test]
fn a_volatile_function_is_called_once_for_each_element_its_call_ranges_over() {
    let called = Called::default();
    let taken = || {
        let mut calls = std::mem::take(&mut *called.lock().unwrap());
        calls.sort_unstable();
        calls
    };
    let mut wrong = Vec::new();
    once(0, |rt| {
        let db = open::open(
            &rt,
            "ticks.adt",
            &Log::new([SCHEMA]),
            &ticking(called.clone()),
        )
        .expect("the database opens");
        rows(
            &db,
            "insert us from [U { id: 1, g: 1 }, U { id: 2, g: 1 }, U { id: 3, g: 2 }]",
        );
        for (text, calls, count) in QUERIES {
            let got = (rows(&db, text), taken());
            if got != (*count, calls.to_vec()) {
                wrong.push(format!(
                    "`{text}` gives {got:?}, not {count} rows by {calls:?}"
                ));
            }
        }
        for (text, calls, state, count) in WRITES {
            rows(&db, text);
            let made = taken();
            let got = (rows(&db, state), made);
            taken();
            if got != (*count, calls.to_vec()) {
                wrong.push(format!(
                    "`{text}` gives {got:?}, not {count} rows by {calls:?}"
                ));
            }
        }
        db.close().expect("the database closes");
    });
    assert!(
        wrong.is_empty(),
        "{} of {} texts:\n{}",
        wrong.len(),
        QUERIES.len() + WRITES.len(),
        wrong.join("\n")
    );
}

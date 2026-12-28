//! Contract: the `Violated` value a statement is refused with is the constraint of least name it
//! violates and the rows that constraint's query returns, whatever the plan of the statement or
//! of the checks, the workers, the morsels and the run. Only the keys the statement draws differ,
//! as a generator promises distinct keys and no order among them. The reference interpreter gives
//! each expected value.

use std::collections::{BTreeMap, BTreeSet};

use std::task::Waker;
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::testing::Knobs;
use adtb::{Completion, Observation, Report, RoleSession, Task, TaskOptions, Value as Val};
use adtb_lang::textual::Form;
use adtb_testkit::common::sleep;

use super::*;

#[path = "transitions.rs"]
mod transitions;

const DECLS: &str = r"type Code = new Text where scalar_len(self) > 1
type Owner = { id: Key owners, name: Text, quota: I64 }
type Thing { id: Key things, owner: Key owners }
  = Red { tag: Text, code: Code }
  | Blue { tag: Text, size: I64 }
relation owners : Owner key id generate sequence
relation things : Thing key id generate uuidv7
  unique (tag) in Red
  unique (owner, size) in Blue
  unique (lower(tag)) in Blue
type Log = { id: Key logs, body: Text }
relation logs : Log key id generate sequence
constraint append_only = from l in deleted(logs) select l
constraint few_reds =
  from o in owners
  where count(t for t in things.Red where t.owner == key o) > 20
  select { who: o.name, quota: o.quota }
constraint owned =
  from o in owners
  where o.quota > 0 and not exists t in things where t.owner == key o
  select o
constraint sizes = from t in things.Blue where t.size > 1000 select t.size
check short on owners (scalar_len(name) < 9)
";

/// The relation clause the second schema declares more indexes after, for its checks and
/// statements to plan by.
const MORE: (&str, &str) = (
    "  unique (lower(tag)) in Blue\n",
    "  unique (lower(tag)) in Blue\n  index (size, tag) in Blue\n  index (owner, tag) in Red\n",
);

/// The owners and the things of each constructor loaded, each owner holding a thing of each.
const OWNERS: u64 = 8;
const THINGS: u64 = 24;

/// The statements drawn of each kind per seed.
const EACH: u64 = 2;
const DRAWS: Range<u64> = 0..1;

/// What a statement violates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Breaks {
    Unique,
    UniqueOfTwo,
    UniqueOfAnExpression,
    Reference,
    ReferenceByDelete,
    Domain,
    Check,
    Constraint,
    Aggregate,
    Absence,
    Transition,
    /// Several constraints at once.
    Several,
}

/// Every kind of constraint that reports rows, with the type of the rows a violation reports.
const BREAKS: [(Breaks, &str); 12] = [
    (Breaks::Unique, "Thing"),
    (Breaks::UniqueOfTwo, "Thing"),
    (Breaks::UniqueOfAnExpression, "Thing"),
    (Breaks::Reference, "Thing"),
    (Breaks::ReferenceByDelete, "Thing"),
    (Breaks::Domain, "Code"),
    (Breaks::Check, "Owner"),
    (Breaks::Constraint, "I64"),
    (Breaks::Aggregate, "{ who: Text, quota: I64 }"),
    (Breaks::Absence, "Owner"),
    (Breaks::Transition, "Log"),
    (Breaks::Several, "I64"),
];

fn owner(k: u64) -> String {
    format!("owners.key({k})")
}

/// Returns the key of thing `k`, whose first byte no generated key has.
fn thing(k: u64) -> String {
    format!("things.key(uuid(\"a0000000-0000-7000-8000-{k:012}\"))")
}

fn load() -> Vec<String> {
    let set = |rows: Vec<String>| rows.join(", ");
    let owners = (1..=OWNERS).map(|k| {
        format!(
            "Owner {{ id: {}, name: \"o{k}\", quota: {} }}",
            owner(k),
            k % 5
        )
    });
    let reds = (0..THINGS).map(|k| {
        let o = owner(k % OWNERS + 1);
        format!(
            "Red {{ id: {}, owner: {o}, tag: \"r{k}\", code: Code(\"code\") }}",
            thing(k)
        )
    });
    let blues = (0..THINGS).map(|k| {
        let o = owner(k % OWNERS + 1);
        format!(
            "Blue {{ id: {}, owner: {o}, tag: \"B{k}\", size: {k} }}",
            thing(100 + k)
        )
    });
    let logs = (1..=4).map(|k| format!("Log {{ id: logs.key({k}), body: \"l{k}\" }}"));
    vec![
        format!(
            "transact\n  insert owners from [{}]\n  insert things from [{}]\n  return 1",
            set(owners.collect()),
            set(reds.chain(blues).collect())
        ),
        format!("insert logs from [{}]", set(logs.collect())),
    ]
}

/// Returns a statement that violates `what`, its rows drawn by `rng`, its things' keys drawn by
/// the statement when `fresh`.
fn statement(rng: &mut Rng, what: Breaks, fresh: bool) -> String {
    let n = 2 + rng.below(4);
    let at = rng.below(THINGS - n);
    let o = |rng: &mut Rng| owner(1 + rng.below(OWNERS));
    let id = |k: u64| match fresh {
        true => String::new(),
        false => format!("id: {}, ", thing(200 + k)),
    };
    let reds = |rng: &mut Rng, tag: &dyn Fn(u64) -> String, code: &dyn Fn(u64) -> String| {
        let rows = (0..n).map(|k| {
            let (id, o) = (id(k), o(rng));
            format!(
                "insert things.Red {{ {id}owner: {o}, tag: {}, code: {} }}",
                tag(k),
                code(k)
            )
        });
        rows.collect::<Vec<_>>()
    };
    let blues = |rng: &mut Rng, tag: &dyn Fn(u64) -> String, size: &dyn Fn(u64) -> u64| {
        let rows = (0..n).map(|k| {
            let (id, o) = (id(k), o(rng));
            format!(
                "insert things.Blue {{ {id}owner: {o}, tag: {}, size: {} }}",
                tag(k),
                size(k)
            )
        });
        rows.collect::<Vec<_>>()
    };
    let new = |k: u64| format!("\"new{k}\"");
    let code = |_: u64| "Code(\"code\")".to_owned();
    let all = |writes: Vec<String>| format!("({})", writes.join(",\n "));
    match what {
        Breaks::Unique if rng.below(2) == 0 => all(reds(rng, &|_| "\"dup\"".into(), &code)),
        Breaks::Unique => all(reds(rng, &|k| format!("\"r{}\"", at + k), &code)),
        Breaks::UniqueOfTwo => format!(
            "update t in things.Blue where t.size >= {at} and t.size < {} \
             set Blue {{ t with owner: owners.key(1), size: 3 }}",
            at + n
        ),
        Breaks::UniqueOfAnExpression => {
            all(blues(rng, &|k| format!("\"b{}\"", at + k), &|k| 500 + k))
        }
        Breaks::Reference => {
            let writes = reds(rng, &new, &code);
            let gone = |w: String| w.replacen("owner: owners.key(", "owner: owners.key(9", 1);
            all(writes.into_iter().map(gone).collect())
        }
        Breaks::ReferenceByDelete => {
            format!(
                "delete o in owners where value(o.id) <= {}",
                1 + rng.below(3)
            )
        }
        Breaks::Domain => all(reds(rng, &new, &|k| format!("Code(\"{}\")", k % 3))),
        Breaks::Check => format!(
            "update o in owners where value(o.id) <= {n} \
             set {{ o with name: o.name ++ \"-too-long\" }}"
        ),
        Breaks::Constraint => all(blues(rng, &new, &|k| 1001 + (k + at) % 3)),
        Breaks::Aggregate => {
            let rows = "from t in things.Red, m in [100, 200, 300, 400, 500, 600, 700, 800, 900]";
            format!(
                "insert things.Red from ({rows}\n  where value(t.owner) <= {n}\n  \
                 select {{ owner: t.owner, tag: t.tag ++ \"/\" ++ text(m), code: t.code }})"
            )
        }
        Breaks::Absence => {
            format!("delete t in things where value(t.owner) > {}", OWNERS - n)
        }
        Breaks::Transition => {
            format!("delete l in logs where value(l.id) <= {}", 1 + rng.below(4))
        }
        Breaks::Several => {
            let mut writes = blues(rng, &|_| "\"B1\"".into(), &|_| 2000 + at);
            writes.extend(reds(rng, &|_| "\"r1\"".into(), &code));
            let apart = |(k, w): (usize, String)| match k as u64 >= n {
                true => w.replace("8000-0000000002", "8000-0000000003"),
                false => w,
            };
            all(writes.into_iter().enumerate().map(apart).collect())
        }
    }
}

/// Returns the rows the report of `constraint` holds for those its denial query gives: of a
/// unique, each row of the pairs `{ a, b }` that share a value, and of the domain of `Code`, the
/// value each row holds, a row holding one.
fn reported(constraint: &str, rows: BTreeSet<Value>) -> BTreeSet<Value> {
    let part = match constraint {
        c if c.starts_with("app::things.unique") => "a",
        "app::Code.domain" => "code",
        _ => return rows,
    };
    let rows = rows.iter().map(|v| {
        v.field(part)
            .unwrap_or_else(|| panic!("a row of `{constraint}` has a field {part}: {v:?}"))
    });
    rows.cloned().collect()
}

/// Returns `v` with each key of a thing the statement drew left out.
fn unnamed(v: Value) -> Value {
    match v {
        Value::Key(k) => match *k {
            Value::Bytes(b) if b[0] != 0xa0 => Value::key(Value::Bytes(Vec::new())),
            k => Value::key(unnamed(k)),
        },
        Value::Ctor(c, fields) => Value::Ctor(
            c,
            (fields.into_iter().map(|(n, f)| (n, unnamed(f)))).collect(),
        ),
        v => v,
    }
}

fn unnamed_all(rows: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut out: Vec<Value> = rows.into_iter().map(unnamed).collect();
    out.sort();
    out
}

/// Returns the engine's row `v` as the reference holds it, read back from its text.
fn read_back(v: &Val, form: &Form) -> Value {
    let text = textual::print(v, form).expect("a reported row prints");
    textual::parse(&text, form).expect("a printed row reads back")
}

/// One way the engine runs the statements.
#[derive(Clone, Copy, Debug)]
struct Way {
    seed: u64,
    workers: usize,
    morsel_rows: Option<usize>,
    indexed: bool,
}

const WAYS: [Way; 4] = {
    const fn way(seed: u64, workers: usize, morsel_rows: Option<usize>, indexed: bool) -> Way {
        Way {
            seed,
            workers,
            morsel_rows,
            indexed,
        }
    }
    [
        way(0, 1, None, false),
        way(1, 4, Some(1), false),
        way(2, 2, Some(3), true),
        way(3, 4, None, true),
    ]
};

/// Returns how each of `texts` ends, all submitted at once as calls the workers run, and the most
/// that ran at one time.
fn submitted(
    rt: &SimRuntime,
    session: &RoleSession<SimRuntime>,
    texts: &[String],
) -> (Vec<Result<(), Error>>, usize) {
    let tasks = texts.iter().map(|text| {
        let task = session.submit_text(text, &[], TaskOptions::default());
        let task = task.unwrap_or_else(|e| panic!("`{text}` is not admitted: {e}"));
        task.supply(usize::MAX);
        task
    });
    let tasks: Vec<Task<SimRuntime>> = tasks.collect();
    let mut ended: Vec<Option<Result<(), Error>>> = vec![None; tasks.len()];
    let mut most = 0;
    while ended.iter().any(Option::is_none) {
        most = most.max(tasks.iter().filter(|t| t.held() > 0).count());
        rt.yield_now();
        for (task, end) in tasks.iter().zip(&mut ended) {
            match task.observe(Waker::noop()) {
                Observation::Pending | Observation::Layout(_) | Observation::Batch(_) => {}
                Observation::End => task.drained(),
                Observation::Done(Completion::Failed(e)) => *end = Some(Err(e)),
                Observation::Done(_) => *end = Some(Ok(())),
            }
        }
        if most == 0 {
            sleep(rt, Duration::from_micros(10));
        }
    }
    (ended.into_iter().flatten().collect(), most)
}

/// The most schedules a way of several workers is run on before two of its calls run at once.
const SCHEDULES: u64 = 16;

/// Returns the refusal of each of `texts` run `way` on schedule `schedule`, in process planned by
/// each of two settings and as a call the workers run beside the others, and the most of those that
/// ran at one time.
fn refusals(
    way: Way,
    draw: u64,
    schedule: u64,
    texts: &[String],
) -> (Vec<[(String, Report); 3]>, usize) {
    let decls = match way.indexed {
        true => {
            assert!(
                DECLS.contains(MORE.0),
                "the schema declares what the indexes follow"
            );
            DECLS.replace(MORE.0, MORE.1)
        }
        false => DECLS.to_owned(),
    };
    let log = adtb_conformance::migrations(&format!("module app\n{decls}"))
        .unwrap_or_else(|e| panic!("the schema has no migrations: {e}"));
    let config = Config {
        switch_rate: 0.05,
        ..Config::default()
    };
    let seed = 100 * draw + way.seed + WAYS.len() as u64 * schedule;
    process(&mut Sim::new(seed, config), |rt| {
        let opts = OpenOptions {
            workers: Some(way.workers),
            testing: Knobs::default().with_morsel_rows(way.morsel_rows),
            ..creating()
        };
        let db = Database::open_in(rt.clone(), "violations.adt", &Log::new(log), &opts)
            .unwrap_or_else(|e| panic!("the engine does not open the schema: {e:?}"));
        write(&db, &load());
        let session = db.role_authority().session("owner").expect("a session");
        let in_process = |rewrites: Rewrites, text: &str| {
            let run = || db.query_text(text, &[], &CallOptions::default());
            with_rewrites(rewrites, run).map(drop)
        };
        let (ended, most) = submitted(&rt, &session, texts);
        let refused = |(text, ended): (&String, Result<(), Error>)| {
            [
                in_process(Rewrites::ALL, text),
                in_process(Rewrites::NONE, text),
                ended,
            ]
            .map(|got| match got {
                Err(Error::Rejected {
                    reason:
                        RejectReason::Violated {
                            constraint,
                            report,
                            redacted: 0,
                        },
                }) => (constraint, report),
                got => panic!("{way:?}: `{text}` gives {got:?}"),
            })
        };
        let out = texts.iter().zip(ended).map(refused).collect();
        drop(session);
        close(db);
        (out, most)
    })
}

#[test]
fn a_violated_value_is_the_references_over_plans_workers_and_runs() {
    let mut met: BTreeMap<Breaks, usize> = BTreeMap::new();
    let mut names: BTreeSet<String> = BTreeSet::new();
    let (mut most, mut drawn, mut parallel) = (0, 0, 0);
    let draws = profile::sweep(DRAWS);
    let runs = (draws.end - draws.start) as usize;
    for draw in draws {
        let mut rng = Rng::new(draw);
        let mut fx = Fixture::new(DECLS);
        for w in load() {
            fx.run(&w)
                .unwrap_or_else(|a| panic!("the reference refuses `{w}`: {a:?}"));
        }
        let mut texts = Vec::new();
        let mut wants = Vec::new();
        for (what, row) in BREAKS {
            for n in 0..EACH {
                let text = statement(&mut rng, what, n % 2 == 1);
                let want = match fx.run(&text) {
                    Err(Abort::Reject(Rejection::Violated { constraint, report })) => {
                        let rows = reported(&constraint, report);
                        (constraint, rows)
                    }
                    got => panic!("draw {draw}, {what:?}: the reference gives {got:?} for {text}"),
                };
                *met.entry(what).or_default() += 1;
                names.insert(want.0.clone());
                most = most.max(want.1.len());
                let form = Form::of(fx.schema(), &fx.ty(row));
                texts.push(text);
                wants.push((want, form));
            }
        }
        let mut first: Vec<Option<Vec<u8>>> = vec![None; texts.len()];
        for way in WAYS {
            let (mut beside, mut schedule) = (0, 0);
            let schedules = if way.workers > 1 { SCHEDULES } else { 1 };
            while beside < 2 && schedule < schedules {
                let (got, most) = refusals(way, draw, schedule, &texts);
                (beside, schedule) = (most, schedule + 1);
                for (i, each) in got.into_iter().enumerate() {
                    let ((name, rows), form) = &wants[i];
                    let named = rows.iter().all(|v| unnamed(v.clone()) == *v);
                    drawn += usize::from(!named);
                    for (constraint, report) in each {
                        let what = format!("draw {draw}, {way:?}: {}", texts[i]);
                        assert_eq!(*name, constraint, "{what}");
                        let got = report.rows().iter().map(|v| read_back(v, form));
                        assert_eq!(unnamed_all(rows.clone()), unnamed_all(got), "{what}");
                        let bytes = first[i].get_or_insert_with(|| report.bytes().to_vec());
                        if named {
                            assert_eq!(bytes, report.bytes(), "{what}: the bytes of the report");
                        }
                    }
                }
            }
            parallel += usize::from(way.workers > 1 && beside > 1);
        }
    }
    for (what, _) in BREAKS {
        let n = met.get(&what).copied().unwrap_or_default();
        profile::assert_reached(&format!("{what:?}"), n, EACH as usize * runs);
    }
    profile::assert_reached("constraints reported", names.len(), 10);
    profile::assert_reached("rows of one report", most, 8);
    profile::assert_reached(
        "ways of several workers running calls at once",
        parallel,
        3 * runs,
    );
    profile::assert_reached("reports of drawn keys", drawn, WAYS.len() * runs);
}

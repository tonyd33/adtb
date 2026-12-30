//! Contract: what the engine prints of a plan is held in the grant of the call that asks for it, so
//! that no text makes it take more than that grant and what planning and running the text takes,
//! however large the plan; and what it stores of a registered query's plan has a bound of its own.

use adtb::testing::Knobs;
use adtb::{
    CallOptions, CreateOptions, Database, Error, Limit, Log, OpenOptions, QueryMemory,
    Registration, RejectReason,
};
use adtb_sys::os::OsRuntime;
use adtb_testkit::profile::assert_reached;
use adtb_testkit::scratch::Scratch;

use super::tasks::version_hash;

const STEPS: &str = "module app
add module app
add type Step { id: I64, next: I64 } = Up | Down | Level
add relation steps : Step key id
";

const GRANT: usize = 4 << 20;

/// The bytes that storing a plan takes at most past those of planning it, whatever its size: 8 MiB
/// of operators, their two texts and their row.
const STORED: usize = 32 << 20;

/// Returns a query of `reads` reads of `steps`, each by key from the row before: a plan of three
/// times the operators for each more.
fn chained(reads: usize) -> String {
    let mut out = "from x0 in app::steps where x0.id == 1".to_owned();
    for i in 1..reads {
        out += &format!(" from x{i} in app::steps where x{i}.id == x{}.next", i - 1);
    }
    format!("{out} select x{}.id", reads - 1)
}

/// Returns the heap `f` held at most past what was live before it, and what it returns.
fn peak<T>(f: impl FnOnce() -> T) -> (usize, T) {
    adtb_heap_cap::take_peak();
    let before = adtb_heap_cap::live();
    let out = f();
    (adtb_heap_cap::take_peak().saturating_sub(before), out)
}

fn run(db: &Database<OsRuntime>, text: &str) -> Result<usize, Error> {
    let rows = db.query_text(text, &[], &CallOptions::default())?;
    Ok(rows.items.into_iter().flatten().count())
}

/// Returns options for a file whose calls take [`GRANT`].
fn options() -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(1),
        testing: Knobs::without_own_work(),
        query_memory: QueryMemory::default().with_per_query(Some(GRANT as u64)),
        ..OpenOptions::default()
    }
}

/// A row of `steps` next to itself.
const ROW: &str = "insert app::steps.Up { id: 1, next: 1 }";

#[test]
fn a_printed_plan_takes_the_grant_of_its_call_and_a_bounded_rest_as_it_grows() {
    let dir = Scratch::new("explain", "printed");
    let file = dir.path().join("app.adt");
    let db = Database::open(file, &Log::new([STEPS]), &options()).expect("the file is created");
    run(&db, ROW).expect("the row is new");
    let past = Error::Rejected {
        reason: RejectReason::StatementLimit {
            limit: Limit::Memory {
                bytes: GRANT as i64,
            },
        },
    };
    let (mut shown, mut refused) = (0, 0);
    for reads in 2..=11 {
        let text = chained(reads);
        let (planned, ran) = peak(|| run(&db, &text));
        assert_eq!(Ok(1), ran, "{reads} reads");
        let (held, explained) = peak(|| run(&db, &format!("explain {text}")));
        match explained {
            Ok(rows) => shown += rows,
            Err(e) => {
                assert_eq!(past, e, "{reads} reads");
                refused += 1;
            }
        }
        assert!(
            held <= planned + 2 * GRANT,
            "`explain` of {reads} reads held {held} bytes, and its run {planned}"
        );
    }
    assert_reached("a plan shown", shown, 3);
    assert_reached("a plan past the grant", refused, 3);
}

#[test]
fn a_stored_plan_takes_a_bounded_rest_as_it_grows_and_its_calls_run_whatever_is_stored() {
    let dir = Scratch::new("explain", "stored");
    let file = dir.path().join("app.adt");
    let db = Database::open(file, &Log::new([STEPS]), &options()).expect("the file is created");
    run(&db, ROW).expect("the row is new");
    let hash = version_hash(STEPS);
    let authority = db.role_authority();
    let owner = authority.session("owner").expect("the owner");
    let mut unshown = Vec::new();
    for reads in [3, 7, 10, 11] {
        let query = chained(reads);
        let head = format!("bundle r{reads}-1.0 pins 1 ({hash}) edition \"2026-10\"");
        let text = format!("{head}\nquery last () -> Set I64 = {query}\n");
        let bundle = Registration::bundle(text).expect("the bundle parses");
        let (planned, ran) = peak(|| run(&db, &query));
        assert_eq!(Ok(1), ran, "{reads} reads");
        let (held, registered) = peak(|| authority.register(&owner, &bundle).map(drop));
        assert_eq!(Ok(()), registered, "{reads} reads");
        assert!(
            held <= 2 * planned + STORED,
            "registering {reads} reads held {held} bytes, and a run of them {planned}"
        );
        let calls = db.registered(&format!("r{reads}-1.0")).expect("it is live");
        let called = calls.call(1, &[], &CallOptions::default());
        assert_eq!(Ok(()), called.map(drop), "{reads} reads");
        let whole = "from p in catalog::plans where starts_with(p.text, \"Unshown\") select p.id";
        unshown.push(run(&db, whole).expect("the plans are read"));
    }
    assert_eq!(vec![0, 0, 1, 2], unshown);
}

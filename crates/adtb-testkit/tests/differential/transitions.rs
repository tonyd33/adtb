//! Contract: a transition constraint is evaluated over the whole transition of each statement,
//! the rows it leaves alone too, however the engine checks it. A constraint that reads `prior` is
//! admitted when its form makes it empty where nothing changes, and refused naming each read
//! otherwise. One that reads `inserted` or `deleted` in an operand of an order, a comparison, a
//! `not` or a condition with an `else` is refused naming the read, and one that reads it under two
//! `not`s, in an arm of a `match` or in a branch of an `if` is admitted. Which of these a drawn
//! constraint is follows from how it is drawn; the reference interpreter gives how each statement
//! ends and the rows it leaves.

use std::collections::{BTreeMap, BTreeSet};

use super::super::*;

const DECLS: &str = "type T { id: I64, g: I64, n: I64 } = P | Q
relation ts : T key id index (g) index (n)
type U = { id: I64, g: I64, n: I64 }
relation us : U key id index (g) index (n)
";

const SEEDS: Range<u64> = 0..45;

/// The statements run under each constraint.
const STATEMENTS: usize = 11;

/// What makes a drawn branch empty where nothing changes, or that nothing does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Branch {
    /// It ranges over rows a statement changes.
    Changed,
    /// It has a condition that such a row exists.
    Exists,
    /// It has a condition false of one row, of two rows whose keys it equates.
    OneRow,
    /// As [`Branch::OneRow`], under a condition that may fault.
    Faulting,
    /// It reads the state before and is empty where nothing changes for no row in particular.
    Prior,
    /// It reads the state after alone.
    State,
    /// It has a condition that such a row exists under two `not`s, as an arm of a `match` or as a
    /// branch of an `if`.
    Signed,
    /// It reads rows a statement changes under a negation or in an operand of an operator.
    Negated,
}

/// The first branch of each seed's constraint, in turn.
const BRANCHES: [Branch; 9] = [
    Branch::Changed,
    Branch::OneRow,
    Branch::Exists,
    Branch::Faulting,
    Branch::Changed,
    Branch::Signed,
    Branch::Prior,
    Branch::State,
    Branch::Negated,
];

/// A drawn branch: its text, the scope of the `prior` it reads and, for [`Branch::Negated`], the
/// read it negates.
struct Drawn {
    branch: Branch,
    text: String,
    prior: Option<&'static str>,
    negated: Option<String>,
}

fn drawn(rng: &mut Rng, branch: Branch) -> Drawn {
    let scope = |rng: &mut Rng| *rng.pick(&["ts", "ts.P", "ts.Q", "us"]);
    let field = |rng: &mut Rng| *rng.pick(&["g", "n"]);
    let op = |rng: &mut Rng| *rng.pick(&["!=", "<", ">"]);
    let of = |r: &str| r.split('.').next().unwrap_or(r).to_owned();
    let changed = *rng.pick(&["inserted", "deleted"]);
    let (r, f) = (scope(rng), field(rng));
    let mut gens = vec![format!("p in prior({r})")];
    let mut conds = Vec::new();
    let faults = "6 / p.n > 1".to_owned();
    let mut negated = None;
    match branch {
        Branch::Changed => {
            let s = scope(rng);
            gens.push(format!("c in {changed}({s})"));
            conds.push(match of(s) == of(r) && rng.below(2) == 0 {
                true => "key c == key p".to_owned(),
                false => format!("c.{} == p.{f}", field(rng)),
            });
            if rng.below(2) == 0 {
                conds.push(format!("c.n {} p.n", op(rng)));
            }
            if rng.below(4) == 0 {
                gens.push(format!("a in {}", scope(rng)));
                conds.push(format!("a.{f} == c.{f}"));
            }
            if rng.below(2) == 0 {
                let on = *rng.pick(&["p", "c"]);
                put(rng, &mut conds, format!("6 / {on}.n > 1"));
            }
        }
        Branch::Exists => {
            let s = scope(rng);
            let mut inner = vec![format!("c.g == p.{f}")];
            if rng.below(2) == 0 {
                put(rng, &mut inner, "6 / c.n > 1".to_owned());
            }
            let inner = inner.join(" and ");
            conds.push(format!("exists c in {changed}({s}) where {inner}"));
            conds.push(match rng.below(3) {
                0 => format!("p.n {} 1", op(rng)),
                1 => faults,
                _ => "p.id > 0".to_owned(),
            });
        }
        Branch::OneRow | Branch::Faulting => {
            gens.push(format!("a in {}", if of(r) == "ts" { "ts" } else { "us" }));
            conds.push("key a == key p".to_owned());
            conds.push(match rng.below(3) {
                0 => "(a.n != p.n or a.g > p.g)".to_owned(),
                _ => format!("a.{f} {} p.{f}", op(rng)),
            });
            if rng.below(3) == 0 {
                conds.swap(0, 1);
            }
            match branch {
                Branch::Faulting => conds.insert(rng.below(2) as usize, faults),
                _ if rng.below(3) == 0 => conds.push(faults),
                _ => {}
            }
        }
        Branch::Prior => match rng.below(3) {
            0 => conds.push(format!("p.{f} == 2")),
            1 => {
                gens.push(format!("a in {}", of(r)));
                conds.push("key a == key p".to_owned());
                conds.push(match rng.below(2) {
                    0 => format!("a.{f} <= p.{f}"),
                    _ => "a.n < p.g".to_owned(),
                });
            }
            _ => {
                gens.push("a in us".to_owned());
                conds.push(format!("a.{f} == p.{f}"));
                conds.push(format!("a.n {} p.n", op(rng)));
            }
        },
        Branch::Signed => {
            gens = vec![format!("p in {r}")];
            let s = scope(rng);
            let read = format!("(exists c in {changed}({s}) where c.g == p.{f})");
            conds.push(match rng.below(4) {
                0 | 1 => format!("not (not {read})"),
                2 => format!("(match p.n == 1 | True -> {read} | False -> False)"),
                _ => format!("(if p.n == 1 then {read} else p.id == 2)"),
            });
        }
        Branch::Negated => {
            gens = vec![format!("p in {r}")];
            let s = scope(rng);
            let read = format!("(exists c in {changed}({s}) where c.g == p.{f})");
            let other = *rng.pick(&["true", "false", "(p.n > 1)"]);
            let order = *rng.pick(&["<", "<=", ">", ">="]);
            conds.push(match rng.below(6) {
                0 => format!("not {read}"),
                1 => format!("(if {read} then p.n == 1 else p.n == 2)"),
                2 => format!("{read} {} (p.n > 1)", rng.pick(&["==", "!="])),
                3 => format!("{other} {order} {read}"),
                _ => format!("{read} {order} {other}"),
            });
            negated = Some(format!("{changed}(app::{s})"));
        }
        Branch::State => {
            gens = vec![format!("p in {r}")];
            conds.push(format!("p.{f} == 2"));
            if rng.below(2) == 0 {
                gens.push(format!("a in {}", scope(rng)));
                conds.push(format!("a.g == p.{f}"));
            }
            if rng.below(4) > 0 {
                put(rng, &mut conds, faults);
            }
        }
    }
    if rng.below(2) == 0 {
        gens.reverse();
    }
    Drawn {
        branch,
        text: format!(
            "from {} where {} select p.id",
            gens.join(", "),
            conds.join(" and ")
        ),
        prior: (!matches!(branch, Branch::State | Branch::Signed | Branch::Negated)).then_some(r),
        negated,
    }
}

/// Put `cond` before, between or after `conds`.
fn put(rng: &mut Rng, conds: &mut Vec<String>, cond: String) {
    let at = rng.below(conds.len() as u64 + 1) as usize;
    conds.insert(at, cond);
}

/// Returns a write of one to three rows, one of each key at most.
fn statement(rng: &mut Rng) -> String {
    let first = rng.below(4);
    let writes: Vec<String> = (0..=rng.below(3))
        .map(|i| {
            let k = 1 + (first + i) % 4;
            let r = *rng.pick(&["ts", "ts", "us"]);
            let (g, n) = (rng.below(3), rng.below(3));
            let ctor = *rng.pick(&["P", "Q"]);
            let into = if r == "ts" { ctor } else { "U" };
            match rng.below(5) {
                0 => format!("delete x in {r} where x.id == {k}"),
                1 if r == "ts" => {
                    format!("update x in ts where x.id == {k} set {ctor} {{ n: {n} }}")
                }
                1 | 2 => format!(
                    "update x in {r} where x.id == {k} set {into} {{ x with g: {g} }}"
                ),
                _ => {
                    format!("insert {r} from [{into} {{ id: {k}, g: {g}, n: {n} }}] unless conflict on key else update old set {into} {{ g: {g}, n: {n} }}")
                }
            }
        })
        .collect();
    match writes.as_slice() {
        [one] => one.clone(),
        many => format!("transact\n  {}", many.join("\n  ")),
    }
}

/// Returns how each of `texts` ends on the engine and the rows it leaves, or the refusal of
/// `constraint`.
fn on_engine(seed: u64, constraint: &str, texts: &[String]) -> Result<Vec<(Got, Got)>, OpenError> {
    let log = [
        format!("module app\nadd module app\n{}", migration()),
        format!("module app\nadd {constraint}\n"),
    ];
    process(&mut Sim::new(seed, Config::default()), |rt| {
        let db = try_open(rt, &log)?;
        let out = (texts.iter())
            .map(|text| {
                let ended = match db.query_text(text, &[], &CallOptions::default()) {
                    Ok(_) => Got::Rows(Vec::new()),
                    Err(e) => engine_failed(e),
                };
                (ended, engine_eval(&db, ROWS))
            })
            .collect();
        close(db);
        Ok(out)
    })
}

const ROWS: &str = "(from x in ts select { r: match x | P y -> \"P\" | Q y -> \"Q\", k: x.id, g: x.g, n: x.n }) union (from x in us select { r: \"U\", k: x.id, g: x.g, n: x.n })";

fn migration() -> String {
    let lines = DECLS.lines().map(|l| format!("add {l}\n"));
    lines.collect()
}

#[test]
fn a_transition_constraint_judges_the_rows_a_statement_leaves_alone_too() {
    let mut met: BTreeMap<(Branch, bool), usize> = BTreeMap::new();
    let (mut refused, mut faulted, mut taken, mut unrelated) = (0, 0, 0, 0);
    let seeds = profile::sweep(SEEDS);
    let runs = seeds.clone().count();
    for seed in seeds {
        let mut rng = Rng::new(seed);
        let first = BRANCHES[seed as usize % BRANCHES.len()];
        let mut branches = vec![drawn(&mut rng, first)];
        if first == Branch::Negated {
            branches.extend([(); 3].map(|()| drawn(&mut rng, first)));
        }
        let second = *rng.pick(&BRANCHES);
        if rng.below(4) == 0 {
            branches.push(drawn(&mut rng, second));
        }
        let query: Vec<String> = branches.iter().map(|b| format!("({})", b.text)).collect();
        let constraint = format!("constraint c = {}", query.join(" union "));
        let open = |b: &&Drawn| matches!(b.branch, Branch::Faulting | Branch::Prior);
        let priors: BTreeSet<&str> = (branches.iter().filter(open))
            .filter_map(|b| b.prior)
            .collect();
        let negated: BTreeSet<&str> = (branches.iter())
            .filter_map(|b| b.negated.as_deref())
            .collect();
        let admitted = priors.is_empty() && negated.is_empty();
        let texts: Vec<String> = (0..STATEMENTS).map(|_| statement(&mut rng)).collect();
        let got = match on_engine(seed, &constraint, &texts) {
            Ok(got) => got,
            Err(OpenError::MigrationRefused {
                version: 2,
                reason:
                    Error::Rejected {
                        reason: RejectReason::SchemaRefused { detail, .. },
                    },
            }) => {
                let reads: Vec<String> = match negated.is_empty() {
                    true => (priors.iter())
                        .map(|r| format!("a statement that changes nothing may violate it, as it reads `prior(app::{r})`: compare it with rows of `inserted` or `deleted` in place of rows the statement may leave alone"))
                        .collect(),
                    false => (negated.iter())
                        .map(|r| format!("`{r}` is read under negation"))
                        .collect(),
                };
                let want: BTreeSet<String> = (reads.iter())
                    .map(|r| format!("constraint app::c is not admitted: {r}"))
                    .collect();
                let lines: BTreeSet<String> = detail.lines().map(str::to_owned).collect();
                let of_read = !want.is_empty() && want == lines;
                assert_ne!(admitted, of_read, "seed {seed}: `{constraint}`: {detail}");
                if admitted {
                    // It has no index-bounded check.
                    continue;
                }
                for b in &branches {
                    *met.entry((b.branch, false)).or_default() += 1;
                }
                continue;
            }
            Err(e) => panic!("seed {seed}: `{constraint}` gives {e:?}"),
        };
        let mut fx = Fixture::new(&format!("{DECLS}{constraint}\n"));
        for (text, (ended, rows)) in texts.iter().zip(got) {
            let before = reference_eval(&fx, ROWS);
            let want = match fx.run(text) {
                Ok(_) => Got::Rows(Vec::new()),
                Err(a) => reference_aborted(a),
            };
            let what = format!("seed {seed}: `{constraint}`\nover {before:?}\n{text}");
            assert_eq!(want, ended, "{what}");
            assert_eq!(reference_eval(&fx, ROWS), rows, "{what}");
            match want {
                Got::Rows(_) => {
                    taken += 1;
                    unrelated += usize::from(before == rows && rows != Got::Rows(Vec::new()));
                }
                Got::Faulted => faulted += 1,
                _ => refused += 1,
            }
        }
        assert!(admitted, "seed {seed}: `{constraint}` is admitted");
        for b in &branches {
            *met.entry((b.branch, true)).or_default() += 1;
        }
    }
    for branch in BRANCHES {
        let admitted = !matches!(branch, Branch::Faulting | Branch::Prior | Branch::Negated);
        let n = met.get(&(branch, admitted)).copied().unwrap_or_default();
        profile::assert_reached(&format!("{branch:?}"), n, profile::share(SEEDS, 2));
    }
    profile::assert_reached("statements refused", refused, runs / 8);
    profile::assert_reached("statements that fault", faulted, runs / 8);
    profile::assert_reached("statements taken", taken, runs * 2);
    profile::assert_reached("statements that change nothing", unrelated, runs / 4);
}

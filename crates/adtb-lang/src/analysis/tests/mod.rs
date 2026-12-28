use std::collections::BTreeMap;

use super::*;
use crate::check::{Checker, check_adhoc, check_schema};
use crate::kernel::{Agg, Kind, Var};
use crate::norm::{self, NormalAdhoc};
use crate::parse::{Options, parse_adhoc, parse_schema, parse_type};
use crate::resolve::Visible;
use crate::schema::{Committed, build};
use crate::types::{RelId, Ty};

mod totality;

const BASE: &str = r"
module auth
type User = { id: Key users, name: Text }
type Follow = { src: Key users, dst: Key users }
type Order = { id: Key orders, user: Key users, total: I64, qty: I64 }
type Post = { id: Key posts, author: Key users, title: Text }
type Reading = { id: Key readings, value: F64 }
type Shape { id: Key shapes } = Circle { r: F64 } | Square { side: F64 }
relation users : User key id generate sequence
relation follows : Follow key (src, dst)
relation orders : Order key id generate sequence
relation posts : Post key id generate sequence
relation readings : Reading key id generate sequence
relation shapes : Shape key id generate sequence
type Session = { id: Key sessions, owner: Option (Key users) }
relation sessions : Session key id generate sequence
";

fn schema(extra: &str) -> Committed {
    let src = format!("{BASE}\n{extra}");
    let parsed = parse_schema(&src, Options::default());
    assert!(
        parsed.diags.is_empty(),
        "{extra}\ndoes not parse: {:?}",
        parsed
            .diags
            .iter()
            .map(|d| d.render(&src))
            .collect::<Vec<_>>()
    );
    let file = parsed.ok().expect("parsed");
    match build(&[(FileId::FIRST, file)]) {
        Ok(s) => s,
        Err(ds) => panic!(
            "{extra}\ndoes not build: {:?}",
            ds.into_iter().map(|d| d.diag.message).collect::<Vec<_>>()
        ),
    }
}

pub(super) fn adhoc(
    extra: &str,
    params: &[(&str, &str)],
    text: &str,
) -> Result<(Committed, Adhoc), Vec<String>> {
    let s = schema(extra);
    let mut tys = BTreeMap::new();
    {
        let c = Checker::of_adhoc(&s, Visible::all(&s));
        for (name, t) in params {
            let parsed = parse_type(t, Options::default()).ok().expect("a type");
            tys.insert(
                name.to_string(),
                c.resolve_type(&parsed, crate::schema::FnTypes::Allowed)
                    .expect("a known type"),
            );
        }
    }
    let parsed = parse_adhoc(text, Options::default());
    assert!(parsed.diags.is_empty(), "{text}\ndoes not parse");
    let program = check_schema(&s).expect("the schema checks");
    let _spend = crate::limit::Spend::of_tokens(parsed.tokens());
    let items = parsed.ok().expect("parsed");
    match check_adhoc(&program, &items, &tys) {
        Ok(a) => Ok((s, a)),
        Err(ds) => Err(ds.into_iter().map(|d| d.message).collect()),
    }
}

/// The normal form of the single item of ad hoc `text`, with the declarations of `extra`.
pub(super) fn adhoc_normal(
    extra: &str,
    params: &[(&str, &str)],
    text: &str,
) -> (Committed, NormalAdhoc) {
    let (s, a) = adhoc(extra, params, text).unwrap_or_else(|e| panic!("{text}\nrefused: {e:?}"));
    let p = check_schema(&s).expect("the schema checks");
    let n = norm::adhoc(&p, &a).expect("normalises");
    (s, n)
}

fn is_total(params: &[(&str, &str)], text: &str) -> bool {
    let (s, n) = adhoc_normal("", params, text);
    Totality::new(&s, RootKind::Query).total(n.terms(), n.items()[0])
}

/// Returns whether the outermost `fix` in the normal form of ad hoc `text` is bounded.
fn fix_bounded(params: &[(&str, &str)], text: &str) -> bool {
    let (_, n) = adhoc_normal("", params, text);
    let fix = reachable(n.terms(), n.items()[0])
        .into_iter()
        .find(|t| n.terms().kind(*t).is_fix())
        .expect("a fix");
    bounded(n.terms(), fix)
}

/// Every term reachable from `root`.
pub(crate) fn reachable(terms: &Terms, root: Tm) -> Vec<Tm> {
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    let mut out = Vec::new();
    while let Some(t) = stack.pop() {
        if seen.insert(t) {
            out.push(t);
            stack.extend(terms.children(t));
        }
    }
    out
}

const HIGHER_ORDER: &str = "
fn twice (x: I64) -> I64 = x + x
fn const_one (x: I64) -> I64 = 1
fn ap (g: I64 -> I64, n: I64) -> I64 = g(n)
fn having (p: Order -> Bool) -> Set (Key orders) = from o in orders where p(o) select key o
fn big () -> Set (Key orders) = having(fn (o: Order) -> o.qty > 10)
fn via_twice (y: I64) -> I64 = ap(twice, y)
fn partial_arg (y: I64) -> I64 = const_one(10 / y)
fn curried () -> I64 = ap(fn (a: I64) -> a * 3, 7)
fn chosen (b: Bool, n: I64) -> I64 = ap(if b then fn (x: I64) -> x else fn (x: I64) -> x + 1, n)
fn or_else [a] (p: Option a, d: a) -> a = match p | None -> d | Some s -> s.value
fn generic_use (p: Option I64) -> I64 = or_else(p, 0)
constraint big_orders = from k in big() where k == k select k
";

#[test]
fn a_let_in_a_normal_form_binds_only_a_value_it_may_not_copy() {
    let c = check_schema(schema(HIGHER_ORDER)).expect("the schema checks");
    let n = norm::program(&c).expect("normalises");
    let mut bodies: Vec<(&Schema, &Terms, Tm)> = n
        .functions()
        .iter()
        .flatten()
        .map(|(_, t)| (c.schema(), n.terms(), *t))
        .collect();
    bodies.extend(n.constraints().map(|(_, t)| (c.schema(), n.terms(), t)));
    let texts = [
        r#"transact
             let u = insert users { name: "eve" }
             insert follows { src: key u, dst: key u }
             return key u"#,
        r#"insert follows { src: key (insert users { name: "nest" }), dst: key (insert users { name: "other" }) }"#,
    ];
    let adhoc: Vec<_> = texts
        .iter()
        .map(|text| adhoc_normal("", &[], text))
        .collect();
    bodies.extend(adhoc.iter().map(|(s, a)| (&**s, a.terms(), a.items()[0])));
    let mut lets = 0;
    for (s, terms, root) in bodies {
        let mut tot = Totality::new(s, RootKind::Query);
        for t in reachable(terms, root) {
            if let Kind::Let(_, b, _) = terms.kind(t) {
                assert!(
                    !tot.copyable(terms, *b),
                    "a `let` of a copyable value: {:?}",
                    terms.node(*b)
                );
                lets += 1;
            }
        }
    }
    assert!(lets >= 2, "the bodies hold {lets} `let`s");
}

#[test]
fn a_fix_using_arithmetic_only_in_a_condition_is_bounded_and_partial() {
    let text = "fix p = (from f in follows select f.dst)
              union (from x in p, f in follows where f.src == x and value(x) + 1 > 0 select f.dst)
         in p";
    assert!(fix_bounded(&[], text));
    assert!(!is_total(&[], text));
}

#[test]
fn a_replace_is_partial_and_a_delete_total() {
    assert!(!is_total(
        &[],
        "update o in orders set Order { o with qty: 0 }"
    ));
    assert!(is_total(&[], "delete o in orders where o.qty == 0"));
}

/// The depth of the `if`s over a shared term.
const SHARED_DEPTH: u32 = 64;

/// Returns an arena with a test term and a variable for a row.
fn shared_arena() -> (Terms, Tm, Var) {
    let mut terms = Terms::default();
    let c = terms.var("c", Ty::Unit);
    let test = terms.add_ill_typed(Kind::Var(c), Ty::Unit);
    let row = terms.var("x", Ty::Unit);
    (terms, test, row)
}

#[test]
fn terms_any_visits_a_shared_term_once() {
    let (mut terms, test, row) = shared_arena();
    let leaf = terms.add_ill_typed(Kind::Var(row), Ty::Unit);
    let t = terms.doubled(test, leaf, 20);
    let mut visits = 0;
    assert!(!terms.any(t, |_| {
        visits += 1;
        false
    }));
    assert_eq!(22, visits);
    let t = terms.doubled(test, leaf, SHARED_DEPTH);
    assert!(!terms.writes(t));
}

#[test]
fn a_write_under_shared_branches_is_checked_for_volatile_reads_once() {
    let s = schema("");
    let c = check_schema(&s).expect("the schema checks");
    let judge = Judge::new(&c);
    let (mut terms, test, row) = shared_arena();
    let rows = terms.add_ill_typed(Kind::Var(row), Ty::Unit);
    let insert = terms.add_ill_typed(Kind::Insert(RelId(0), rows), Ty::Change);
    let t = terms.doubled(test, insert, SHARED_DEPTH);
    assert!(!volatile::write_depends_on_volatile(&s, &judge, &terms, t));
}

#[test]
fn a_sum_over_shared_branches_is_checked_for_merged_bindings_once() {
    let (mut terms, test, row) = shared_arena();
    let users = terms.add_ill_typed(Kind::Rel(RelId(0), None), Ty::Unit);
    let element = terms.add_ill_typed(Kind::Var(row), Ty::Unit);
    let yielded = terms.add_ill_typed(Kind::Singleton(element), Ty::Unit);
    let each = terms.add_ill_typed(Kind::For(row, users, yielded), Ty::Unit);
    let shared_comprehensions = terms.doubled(test, each, SHARED_DEPTH);
    let shared_source = {
        let source = terms.doubled(test, users, SHARED_DEPTH);
        terms.add_ill_typed(Kind::For(row, source, yielded), Ty::Unit)
    };
    let shared_select = {
        let body = terms.doubled(test, yielded, SHARED_DEPTH);
        terms.add_ill_typed(Kind::For(row, users, body), Ty::Unit)
    };
    for (what, source) in [
        ("comprehensions", shared_comprehensions),
        ("source", shared_source),
        ("select", shared_select),
    ] {
        let y = terms.var("y", Ty::Unit);
        let body = terms.add_ill_typed(Kind::Var(y), Ty::Unit);
        let sum = terms.add_ill_typed(
            Kind::Agg {
                op: Agg::Sum,
                nonempty: false,
                var: y,
                source,
                body,
            },
            Ty::Unit,
        );
        assert_eq!(Ok(()), ranges_over_bindings(&terms, sum), "shared {what}");
    }
}

#[test]
fn a_call_of_a_host_function_draws_only_when_volatile() {
    let extra = r#"fn stamp (t: Text) -> Text = host "stamp" version "1"
fn pure (t: Text) -> Text = host "pure" version "1" deterministic"#;
    let (s, n) = adhoc_normal(extra, &[], r#"[stamp("x"), pure("x")]"#);
    let mut tot = Totality::new(&s, RootKind::Query);
    let call = |name: &str| {
        reachable(n.terms(), n.items()[0])
            .into_iter()
            .find(|t| {
                (n.terms().kind(*t).as_call())
                    .is_some_and(|(func, _)| s.function(func).name == name)
            })
            .expect("a call")
    };
    assert!(tot.draws(n.terms(), call("stamp")));
    assert!(!tot.draws(n.terms(), call("pure")));
}

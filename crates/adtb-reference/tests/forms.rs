//! Kernel forms, primitives and faults, driven through the front end.

use adtb_reference::{Abort, Fault, Value, days_from_civil};
use adtb_testkit::fixture::*;

const SCHEMA: &str = r"
type User = { id: Key users, name: Text }
relation users : User key id generate sequence
type Order = { id: Key orders, user: Key users, total: I64 }
relation orders : Order key id generate sequence
type Price = { id: Key prices, amount: Decimal 2 }
relation prices : Price key id generate sequence
type Reading = { id: Key readings, v: F64 }
relation readings : Reading key id generate sequence
type Stage ordered = Draft | Sent { at: I64 } | Paid { at: I64, ref: Text }
type Doc = { id: Key docs, stage: Stage }
relation docs : Doc key id generate sequence
type Member = { user: Key users, team: Text }
relation members : Member key (user, team)

fn twice [a: Num] (x: a) -> a = x + x
";

fn fixture() -> Fixture {
    let mut f = Fixture::new(SCHEMA);
    f.rows(
        "users",
        r#"[User { id: users.key(1), name: "ann" },
            User { id: users.key(2), name: "bo" },
            User { id: users.key(3), name: "" }]"#,
    );
    f.rows(
        "orders",
        r"[Order { id: orders.key(1), user: users.key(1), total: 9223372036854775807 },
            Order { id: orders.key(2), user: users.key(1), total: 1 },
            Order { id: orders.key(3), user: users.key(2), total: -1 },
            Order { id: orders.key(4), user: users.key(2), total: 0 }]",
    );
    f.rows(
        "prices",
        "[Price { id: prices.key(1), amount: 1.25 }, Price { id: prices.key(2), amount: 2.50 }]",
    );
    f.rows_with(
        "readings",
        "[Reading { id: readings.key(1), v: x }, Reading { id: readings.key(2), v: y },
          Reading { id: readings.key(3), v: z }]",
        &[
            ("x", "F64", Value::F64(f64::NAN)),
            ("y", "F64", Value::F64(f64::INFINITY)),
            ("z", "F64", Value::F64(-1.5)),
        ],
    );
    f.rows(
        "docs",
        r#"[Doc { id: docs.key(1), stage: Paid { at: 1, ref: "a" } },
            Doc { id: docs.key(2), stage: Sent { at: 9 } },
            Doc { id: docs.key(3), stage: Draft }]"#,
    );
    f
}

fn fault(f: Fault) -> Result<Value, Abort> {
    Err(Abort::Fault(f))
}

fn dec(d: i128, s: u8) -> Value {
    Value::Decimal(d, s)
}

fn i64p(name: &str, v: i64) -> (&str, &'static str, Value) {
    (name, "I64", int(v))
}

#[test]
fn integer_arithmetic_faults_outside_its_type() {
    let f = fixture();
    let max = [i64p("x", i64::MAX)];
    assert_eq!(fault(Fault::ArithmeticOverflow), f.eval_with("x + 1", &max));
    let min = [i64p("x", i64::MIN)];
    assert_eq!(fault(Fault::ArithmeticOverflow), f.eval_with("-x", &min));
    assert_eq!(
        fault(Fault::ArithmeticOverflow),
        f.eval_with("x / -1", &min)
    );
    assert_eq!(Ok(int(0)), f.eval_with("x % -1", &min));
    assert_eq!(
        fault(Fault::ArithmeticOverflow),
        f.eval_with("abs(x)", &min)
    );
    let small = [("x", "I8", int(127))];
    assert_eq!(
        fault(Fault::ArithmeticOverflow),
        f.eval_with("x + 1", &small)
    );
    assert_eq!(Ok(int(126)), f.eval_with("x - 1", &small));
}

#[test]
fn float_aggregates_and_nan() {
    let f = fixture();
    assert_eq!(
        Ok(Value::some(Value::F64(f64::NAN))),
        f.eval("max(r.v for r in readings)"),
        "NaN is greater than every other float"
    );
    assert_eq!(
        Ok(Value::some(Value::F64(-1.5))),
        f.eval("min(r.v for r in readings)")
    );
    assert_eq!(
        Ok(Value::some(Value::F64(f64::NAN))),
        f.eval("avg(r.v for r in readings)")
    );
    let p = [
        ("x", "F64", Value::F64(f64::NAN)),
        ("y", "F64", Value::F64(f64::INFINITY)),
    ];
    assert_eq!(Ok(Value::bool(true)), f.eval_with("x == x", &p));
    assert_eq!(Ok(Value::bool(true)), f.eval_with("x > y", &p));
    let z = [("x", "F64", Value::F64(0.0))];
    assert_eq!(Ok(Value::F64(0.0)), f.eval_with("-x", &z));
    assert_eq!(Ok(Value::F64(f64::NAN)), f.eval_with("x / x", &z));
    assert_eq!(Ok(Value::F64(f64::INFINITY)), f.eval_with("1.0 / x", &z));
}

#[test]
fn decimals_keep_their_scale() {
    let f = fixture();
    assert_eq!(Ok(dec(175, 2)), f.eval("1.25 + 0.5"));
    assert_eq!(Ok(dec(1875, 3)), f.eval("1.5 * 1.25"));
    assert_eq!(Ok(dec(-125, 2)), f.eval("-1.25"));
    let scales = [
        ("x", "Decimal 1", dec(10, 1)),
        ("y", "Decimal 2", dec(100, 2)),
    ];
    assert_eq!(Ok(Value::bool(true)), f.eval_with("x == y", &scales));
    let scales = [
        ("x", "Decimal 1", dec(15, 1)),
        ("y", "Decimal 2", dec(149, 2)),
    ];
    assert_eq!(Ok(Value::bool(true)), f.eval_with("x > y", &scales));
    assert_eq!(Ok(dec(3333, 4)), f.eval("div(1.00, 3.00, 4, HalfEven)"));
    assert_eq!(Ok(dec(6667, 4)), f.eval("div(2.0, 3.0, 4, HalfUp)"));
    assert_eq!(Ok(dec(234, 2)), f.eval("round(2.345, 2, HalfEven)"));
    assert_eq!(Ok(dec(235, 2)), f.eval("round(2.345, 2, HalfUp)"));
    assert_eq!(Ok(dec(-235, 2)), f.eval("round(-2.345, 2, Floor)"));
    assert_eq!(Ok(dec(1500, 3)), f.eval("rescale(1.5, 3)"));
    assert_eq!(fault(Fault::DivisionByZero), f.eval("div(1.0, 0.0, 2, Up)"));
    assert_eq!(Ok(dec(375, 2)), f.eval("sum(p.amount for p in prices)"));
}

#[test]
fn decimal_overflow_is_past_38_digits() {
    let f = fixture();
    let big = [
        ("x", "Decimal 0", dec(10i128.pow(38) - 1, 0)),
        ("y", "Decimal 0", dec(1, 0)),
    ];
    assert_eq!(fault(Fault::ArithmeticOverflow), f.eval_with("x + y", &big));
    assert_eq!(Ok(Value::none()), f.eval_with("checked_add(x, y)", &big));
    assert_eq!(Ok(dec(10i128.pow(38) - 2, 0)), f.eval_with("x - y", &big));
    assert_eq!(
        fault(Fault::ArithmeticOverflow),
        f.eval_with("rescale(x, 2)", &big)
    );
}

#[test]
#[expect(clippy::cognitive_complexity, reason = "split it below the threshold")]
fn conversions_fault_or_round() {
    let f = fixture();
    assert_eq!(fault(Fault::OutOfRange), f.eval("i8(300)"));
    assert_eq!(Ok(Value::none()), f.eval("checked_i8(300)"));
    assert_eq!(Ok(Value::some(int(-128))), f.eval("checked_i8(-128)"));
    assert_eq!(Ok(int(2)), f.eval("i32(2.5, HalfEven)"));
    assert_eq!(Ok(int(3)), f.eval("i32(2.5, HalfUp)"));
    assert_eq!(Ok(int(-3)), f.eval("i64(-2.5, Floor)"));
    assert_eq!(Ok(dec(300, 2)), f.eval("decimal(3, 2)"));
    assert_eq!(Ok(Value::F64(0.1)), f.eval("f64(0.1)"));
    assert_eq!(Ok(Value::F32(0.1)), f.eval("f32(0.1)"));
    let nan = [("x", "F64", Value::F64(f64::NAN))];
    assert_eq!(
        fault(Fault::NotFinite),
        f.eval_with("i64(x, HalfEven)", &nan)
    );
    assert_eq!(
        fault(Fault::NotFinite),
        f.eval_with("decimal(x, 2, HalfEven)", &nan)
    );
    let huge = [("x", "F64", Value::F64(1e300))];
    assert_eq!(fault(Fault::OutOfRange), f.eval_with("f32(x)", &huge));
    assert_eq!(Ok(Value::none()), f.eval_with("checked_f32(x)", &huge));
    assert_eq!(fault(Fault::OutOfRange), f.eval_with("i64(x, Down)", &huge));
    let tenth = [("x", "F64", Value::F64(0.1))];
    assert_eq!(
        Ok(dec(10, 2)),
        f.eval_with("decimal(x, 2, HalfEven)", &tenth)
    );
    assert_eq!(Ok(dec(11, 2)), f.eval_with("decimal(x, 2, Up)", &tenth));
}

#[test]
fn text_functions() {
    let f = fixture();
    assert_eq!(Ok(text("ann bo")), f.eval(r#""ann" ++ " " ++ "bo""#));
    assert_eq!(Ok(int(3)), f.eval(r#"scalar_len("añb")"#));
    assert_eq!(Ok(int(4)), f.eval(r#"bytes_len("añb")"#));
    assert_eq!(Ok(Value::bool(true)), f.eval(r#"starts_with("abc", "ab")"#));
    assert_eq!(Ok(Value::bool(true)), f.eval(r#"ends_with("abc", "bc")"#));
    assert_eq!(Ok(Value::bool(true)), f.eval(r#"contains("abc", "")"#));
    assert_eq!(Ok(text("straße")), f.eval(r#"lower("STRAßE")"#));
    assert_eq!(Ok(text("STRASSE")), f.eval(r#"upper("straße")"#));
    assert_eq!(Ok(Value::some(text("hé"))), f.eval(r#"utf8(bytes("hé"))"#));
}

#[test]
fn grapheme_len_counts_clusters() {
    let f = fixture();
    assert_eq!(Ok(int(2)), f.eval("grapheme_len(\"e\u{301}x\")"));
}

#[test]
fn matches_finds_a_pattern_anywhere() {
    let f = fixture();
    assert_eq!(
        Ok(Value::bool(true)),
        f.eval(r#"matches("a@b", "^[^@]+@[^@]+$")"#)
    );
    assert_eq!(Ok(Value::bool(true)), f.eval(r#"matches("xaby", "ab")"#));
    assert_eq!(Ok(Value::bool(false)), f.eval(r#"matches("xaby", "^ab")"#));
}

#[test]
fn text_of_a_value() {
    let f = fixture();
    assert_eq!(Ok(text("-12")), f.eval("text(-12)"));
    assert_eq!(Ok(text("1.50")), f.eval("text(1.50)"));
    assert_eq!(Ok(text("-0.05")), f.eval("text(-0.05)"));
    assert_eq!(Ok(text("30s")), f.eval("text(30s)"));
    let i = [("t", "Instant", Value::Instant(1_000_001))];
    assert_eq!(
        Ok(text("1970-01-01T00:00:01.000001Z")),
        f.eval_with("text(t)", &i)
    );
    let canonical = "0190a4b2-7c3e-7d4f-9a21-5b6c7d8e9f01";
    assert_eq!(
        Ok(text(canonical)),
        f.eval(r#"text(uuid("0190A4B2-7C3E-7D4F-9A21-5B6C7D8E9F01"))"#)
    );
    assert_eq!(fault(Fault::InvalidText), f.eval(r#"uuid("0190a4b2")"#));
    let nan = [("x", "F64", Value::F64(f64::NAN))];
    assert_eq!(Ok(text("NaN")), f.eval_with("text(x)", &nan));
}

#[test]
fn print_gives_the_textual_syntax() {
    let f = fixture();
    assert_eq!(Ok(text("users.key(1)")), f.eval("print(users.key(1))"));
    assert_eq!(
        Ok(text(r#"User { id: users.key(1), name: "a\"b" }"#)),
        f.eval(r#"print(User { id: users.key(1), name: "a\"b" })"#)
    );
    assert_eq!(Ok(text(r"[2, 10]")), f.eval("print([10, 2, 10])"));
    assert_eq!(
        Ok(text(r#"members.key(team: "x", user: users.key(1))"#)),
        f.eval(r#"print(members.key(user: users.key(1), team: "x"))"#)
    );
}

#[test]
fn spans() {
    let f = fixture();
    assert_eq!(fault(Fault::InvalidSpan), f.eval("span(2, 1)"));
    assert_eq!(
        Ok(Value::bool(true)),
        f.eval("overlaps(span(1, 3), span(2, 4))")
    );
    assert_eq!(
        Ok(Value::bool(false)),
        f.eval("overlaps(span(1, 2), span(2, 4))")
    );
    assert_eq!(
        Ok(Value::bool(true)),
        f.eval("covers(span(1, 5), span(2, 4))")
    );
    assert_eq!(Ok(Value::bool(true)), f.eval("covers(span(1, 5), 1)"));
    assert_eq!(Ok(Value::bool(false)), f.eval("covers(span(1, 5), 5)"));
    assert_eq!(Ok(int(3)), f.eval("end(span(1, 3))"));
}

#[test]
fn time_arithmetic() {
    let f = fixture();
    assert_eq!(Ok(Value::Duration(330_000_000)), f.eval("30s + 5min"));
    assert_eq!(Ok(Value::Duration(60_000_000)), f.eval("30s * 2"));
    assert_eq!(fault(Fault::DivisionByZero), f.eval("30s / 0"));
    assert_eq!(Ok(Value::Duration(-1_000)), f.eval("-millis(1)"));
    assert_eq!(fault(Fault::OutOfRange), f.eval("days(3000000000)"));
    assert_eq!(
        Ok(Value::Period {
            months: 24,
            days: 0
        }),
        f.eval("years(2)")
    );
    let jan31 = Value::Date(days_from_civil(2021, 1, 31));
    let d = [("d", "Date", jan31)];
    assert_eq!(
        Ok(Value::Date(days_from_civil(2021, 2, 28))),
        f.eval_with("add_period(d, months(1), Clamp)", &d)
    );
    assert_eq!(
        Ok(Value::none()),
        f.eval_with("add_period(d, months(1), Reject)", &d)
    );
    assert_eq!(
        Ok(Value::some(Value::Date(days_from_civil(2021, 3, 31)))),
        f.eval_with("add_period(d, months(2), Reject)", &d)
    );
    let i = [
        ("a", "Instant", Value::Instant(10)),
        ("b", "Instant", Value::Instant(4)),
    ];
    assert_eq!(Ok(Value::Duration(6)), f.eval_with("a - b", &i));
    assert_eq!(
        Ok(Value::Instant(10 + 30_000_000)),
        f.eval_with("a + 30s", &i)
    );
}

#[test]
fn ordered_sums_order_by_constructor_then_fields() {
    let f = fixture();
    let got = f.value("from d in docs select d.stage order by d.stage");
    let Value::List(stages) = got else {
        panic!("an ordered result")
    };
    assert_eq!(
        vec![Some(0), Some(1), Some(2)],
        stages.iter().map(Value::tag).collect::<Vec<_>>()
    );
    let less = |a: &str, b: &str| {
        f.eval_with(
            "x < y",
            &[("x", "Stage", f.value(a)), ("y", "Stage", f.value(b))],
        )
    };
    assert_eq!(
        Ok(Value::bool(true)),
        less("Sent { at: 100 }", r#"Paid { at: 0, ref: "a" }"#)
    );
    assert_eq!(
        Ok(Value::bool(true)),
        less(r#"Paid { at: 1, ref: "b" }"#, r#"Paid { at: 2, ref: "a" }"#)
    );
    assert_eq!(Ok(Value::bool(true)), less("Draft", "Sent { at: 0 }"));
}

#[test]
fn generic_functions_run_at_their_type_arguments() {
    let f = fixture();
    assert_eq!(Ok(int(6)), f.eval("twice(3)"));
    assert_eq!(Ok(dec(300, 2)), f.eval("twice(1.50)"));
    let small = [("x", "I8", int(100))];
    assert_eq!(
        fault(Fault::ArithmeticOverflow),
        f.eval_with("twice(x)", &small)
    );
}

#[test]
fn caller_is_the_given_principal() {
    let _spend = adtb_lang::limit::Spend::unbounded();
    let f = fixture();
    let items = adtb_lang::parse::parse_adhoc("caller", adtb_lang::parse::Options::default())
        .ok()
        .unwrap();
    let adhoc = adtb_lang::check::check_adhoc(f.compiled(), &items, &Default::default()).unwrap();
    let anon = Value::Ctor(2, Vec::new());
    assert_eq!(
        Ok(anon.clone()),
        f.interp()
            .with_caller(anon)
            .eval(adhoc.terms(), adhoc.items()[0], &[])
    );
}

#[test]
fn at_needs_history() {
    let f = fixture();
    let got = f.eval_with(
        "at instant t { from u in users select u }",
        &[("t", "Instant", Value::Instant(0))],
    );
    assert!(matches!(got, Err(Abort::NotYet(_))), "{got:?}");
}

#[test]
fn parse_reads_the_textual_syntax() {
    let f = fixture();
    assert_eq!(Ok(Value::some(int(12))), f.eval(r#"I64.parse("12")"#));
    assert_eq!(Ok(Value::none()), f.eval(r#"I64.parse("twelve")"#));
}

#[test]
fn zones_name_instants() {
    let f = fixture();
    let i = [("t", "Instant", Value::Instant(1_000_000))];
    assert_eq!(
        Ok(Value::Instant(1_000_000)),
        f.eval_with(r#"to_instant(in_zone(t, "UTC"))"#, &i)
    );
    assert_eq!(
        fault(Fault::UnknownZone),
        f.eval_with(r#"in_zone(t, "Nowhere/Special")"#, &i)
    );
}

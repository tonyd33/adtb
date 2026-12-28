mod admission;
mod history;
mod sched;
mod textual;

use std::sync::Arc;

use adtb_lang::check::check_schema;
use adtb_lang::kernel::{Build, CaseArm, Const, Kind, Prim, Terms, Tm};
use adtb_lang::parse::{Options, parse_schema};
use adtb_lang::schema::{Committed, Schema, build};
use adtb_lang::span::FileId;
use adtb_lang::textual::Form;
use adtb_lang::types::{Base, CtorSet, Ty};

use super::code::{Compiler, Shared};
use super::frame::Frame;
use super::ir::AggOp;
use super::join::spilled_slot;
use super::prim::{
    Arith, DecOp, DurationOp, FloatOp, IntOp, Op, PeriodOp, PointOp, SpanOp, TextOp, Width,
    ZonedOp, apply,
};
use super::sink::aggregate;
use super::spill::{put, record};
use super::value::{F32, F64, Val};
use super::{
    Broken, Budget, Conv, Error, Exceeded, Fault, Rot, from_stored, from_stored_row, to_key,
    to_stored,
};
use crate::heap::FieldType;
use crate::key::{KeyType, Scalar, Value};

fn run(op: Op, xs: &[Val]) -> Result<Val, Fault> {
    let refs: Vec<&Val> = xs.iter().collect();
    apply(&op, &refs).expect("a supported operation")
}

#[test]
fn grants_take_from_the_budget_and_return_to_it() {
    let budget = Budget::new(1000);
    let a = budget.admit(600).expect("fits");
    assert!(budget.admit(600).is_none());
    let b = budget.admit(400).expect("fits");
    assert_eq!(1000, budget.granted());
    drop(a);
    assert_eq!(400, budget.granted());
    let mut arena = b.take(100).expect("within the grant");
    assert_eq!(
        Err(Error::StatementLimit(Exceeded::Memory { limit: 400 })),
        arena.grow(301)
    );
    arena.grow(300).expect("within the grant");
    assert_eq!(400, b.used());
    drop(arena);
    assert_eq!(0, b.used());
    assert_eq!(400, b.peak());
    drop(b);
    assert_eq!(0, budget.granted());
}

#[test]
fn an_arena_returns_what_it_releases_and_takes_over_what_it_absorbs() {
    let budget = Budget::new(1000);
    let g = budget.admit(500).expect("fits");
    let mut a = g.take(300).expect("within the grant");
    a.release(100);
    assert_eq!(200, g.used());
    a.release(1000);
    assert_eq!(0, a.bytes());
    assert_eq!(0, g.used());
    let b = g.take(150).expect("within the grant");
    a.absorb(b);
    assert_eq!(150, a.bytes());
    assert_eq!(150, g.used());
    drop(a);
    assert_eq!(0, g.used());
}

#[test]
fn a_spilled_value_reads_back_equal() {
    let vals = vec![
        Val::Int(-5),
        Val::F32(F32::new(f32::NAN)),
        Val::F64(F64::new(-2.5)),
        Val::Decimal(-123_456_789_012_345_678_901_234_567),
        Val::text("naïve"),
        Val::Bytes(Arc::from(&[0u8, 255, 7][..])),
        Val::SortKey(Arc::from(&[9u8][..])),
        Val::Instant(i64::MIN),
        Val::Date(-3),
        Val::Time(86_399_999_999),
        Val::DateTime(42),
        Val::Zoned {
            local: 7,
            zone: Arc::from("Europe/Paris"),
        },
        Val::Duration(-1),
        Val::Period {
            months: -2,
            days: 30,
        },
        Val::tag(3),
        Val::ctor(1, vec![Val::Int(1), Val::empty_set()]),
        Val::record(vec![Val::bool(true), Val::none()]),
        Val::set([Val::Int(2), Val::Int(1)].into_iter().collect()),
        Val::List(Arc::from(vec![Val::Int(2), Val::Int(1)])),
        Val::Placeholder {
            occurrence: 7,
            scope: Arc::from(vec![Val::Int(3), Val::text("x")]),
        },
    ];
    let mut bytes = Vec::new();
    for v in &vals {
        put(v, &mut bytes);
    }
    assert_eq!(Ok(vals), record(&bytes));
    assert_eq!(
        Err(Rot::SpillUndecoded.into()),
        record(&bytes[..bytes.len() - 1])
    );
}

fn broken<T: std::fmt::Debug>(r: Result<T, Error>) -> Broken {
    match r {
        Err(Error::Internal(what)) => *what,
        other => panic!("{other:?} is not an internal error"),
    }
}

fn broken_op(op: Op, xs: &[Val]) -> Broken {
    let refs: Vec<&Val> = xs.iter().collect();
    broken(apply(&op, &refs))
}

#[test]
fn a_primitive_of_mistyped_operands_is_an_internal_error() {
    let day = Val::Duration(86_400_000_000);
    let cases = [
        (
            Op::Text(TextOp::ConcatText),
            vec![Val::Int(1), Val::Int(2)],
            "text",
        ),
        (
            Op::Text(TextOp::ConcatBytes),
            vec![Val::text("a"), Val::text("b")],
            "bytes",
        ),
        (
            Op::Int(IntOp::Arith(Arith::Add, Width::I64)),
            vec![Val::text("a"), Val::Int(1)],
            "an integer",
        ),
        (
            Op::Decimal(DecOp::Mul),
            vec![Val::Int(1), Val::Int(2)],
            "a decimal",
        ),
        (
            Op::Duration(DurationOp::Add),
            vec![Val::Int(1), Val::Int(2)],
            "a duration",
        ),
        (Op::Period(PeriodOp::Neg), vec![Val::Int(1)], "a period"),
        (Op::Float(FloatOp::Neg), vec![Val::Int(1)], "a float"),
        (
            Op::Point(PointOp::Shift { sub: false }),
            vec![Val::text("a"), day],
            "an instant or a date-time",
        ),
        (
            Op::Point(PointOp::Diff),
            vec![Val::Instant(0), Val::DateTime(0)],
            "two instants or two date-times",
        ),
        (
            Op::Point(PointOp::DateDiff),
            vec![Val::Int(1), Val::Int(2)],
            "two dates",
        ),
        (
            Op::Zoned(ZonedOp::ToInstant),
            vec![Val::Instant(0)],
            "a zoned date-time",
        ),
        (
            Op::Zoned(ZonedOp::New { reject: false }),
            vec![Val::Date(0), Val::text("UTC"), Val::tag(0)],
            "a date-time",
        ),
        (
            Op::Zoned(ZonedOp::InZone),
            vec![Val::Date(0), Val::text("UTC")],
            "an instant",
        ),
        (
            Op::Span(SpanOp::Start),
            vec![Val::Int(1)],
            "values with fields",
        ),
        (
            Op::Point(PointOp::AddPeriod { reject: false }),
            vec![Val::Int(1), Val::Period { months: 1, days: 0 }, Val::tag(0)],
            "a date, a date-time or a zoned date-time",
        ),
        (
            Op::Decimal(DecOp::Round { from: 2, to: 0 }),
            vec![Val::Decimal(150), Val::Int(0), Val::Int(0)],
            "a Rounding",
        ),
    ];
    for (op, xs, want) in cases {
        let what = broken_op(op.clone(), &xs);
        let named = match &what {
            Broken::Operand { want: w, found } => *w == want && xs.contains(found),
            Broken::Operands {
                want: w,
                left,
                right,
            } => *w == want && *left == xs[0] && *right == xs[1],
            _ => false,
        };
        assert!(named, "{op:?} of {xs:?}: {what}");
    }
}

#[test]
fn a_checked_primitive_of_mistyped_operands_is_an_internal_error_not_none() {
    let op = Op::Checked(Box::new(Op::Int(IntOp::Arith(Arith::Div, Width::I64))));
    let found = Val::text("a");
    let what = broken_op(op, &[found.clone(), Val::Int(0)]);
    assert_eq!(
        Broken::Operand {
            want: "an integer",
            found
        },
        what
    );
}

#[test]
fn an_aggregate_over_mistyped_members_is_an_internal_error() {
    let cases = [
        (AggOp::SumInt(Base::I64), Val::text("a"), "integers"),
        (AggOp::SumDecimal, Val::Int(1), "decimals"),
        (AggOp::SumF32, Val::Int(1), "floats"),
        (AggOp::SumF64, Val::Int(1), "floats"),
        (AggOp::AvgF64 { wrap: true }, Val::Int(1), "floats"),
    ];
    for (op, found, want) in cases {
        let what = broken(aggregate(op, vec![found.clone()]));
        assert_eq!(Broken::Ranged { want, found }, what, "{op:?}");
    }
}

#[test]
fn an_aggregate_that_is_not_an_option_over_no_members_is_an_internal_error() {
    for op in [
        AggOp::Min { wrap: false },
        AggOp::Max { wrap: false },
        AggOp::AvgF64 { wrap: false },
    ] {
        assert_eq!(
            Broken::EmptyRange,
            broken(aggregate(op, Vec::new())),
            "{op:?}"
        );
    }
    assert_eq!(
        Ok(Val::none()),
        aggregate(AggOp::Min { wrap: true }, Vec::new())
    );
}

#[test]
fn a_stored_or_key_value_of_another_type_is_an_internal_error() {
    let (text, one, tag) = (Val::text("a"), Val::Int(1), Val::tag(3));
    let not = |value, scalar| Broken::NotScalar { value, scalar };
    assert_eq!(
        not(text.clone(), Scalar::I64),
        broken(to_key(&KeyType::Scalar(Scalar::I64), &text))
    );
    assert_eq!(
        not(one.clone(), Scalar::Text),
        broken(to_stored(&FieldType::Scalar(Scalar::Text), &one))
    );
    let ty = FieldType::Sum(Vec::new());
    let what = broken(to_stored(&ty, &tag));
    assert_eq!(Broken::NotStored { value: tag, ty }, what);
}

#[test]
fn a_stored_value_not_of_its_conversion_is_an_internal_error_naming_the_outer_value() {
    let one = || Value::I64(1);
    let row = Value::Record(vec![one(), one()]);
    let not = |v: &Value| Error::from(Broken::NotConverted(v.clone()));
    assert_eq!(
        Err(not(&row)),
        from_stored_row(&[Conv::Scalar], &[one(), one()])
    );
    let decl = Conv::Decl(vec![vec![Conv::Scalar]]);
    let past = Value::Sum {
        ctor: 1,
        fields: vec![one()],
    };
    assert_eq!(Err(not(&past)), from_stored(&decl, &past));
    let short = Value::Sum {
        ctor: 0,
        fields: Vec::new(),
    };
    assert_eq!(Err(not(&short)), from_stored(&decl, &short));
    assert_eq!(Err(not(&one())), from_stored(&decl, &one()));
}

#[test]
fn a_spilled_row_naming_no_variable_of_the_plan_is_rot() {
    let var = |i: i64| spilled_slot(&Val::Int(i), 3);
    let rot = Err(Error::Corrupt(Rot::DeferredNoVariable));
    assert_eq!(Ok(2), var(2));
    assert_eq!(rot, var(3));
    assert_eq!(rot, var(-1));
    assert_eq!(rot, var(1 << 32));
}

#[test]
fn deferred_rows_binding_a_variable_twice_out_of_order_or_past_the_plan_are_rot() {
    let row = |vs: &[u32]| {
        vs.iter()
            .map(|&v| (v, Val::Int(i64::from(v))))
            .collect::<Vec<_>>()
    };
    let grant = Budget::new(1 << 20).admit(1 << 20).expect("a grant");
    let rebuilt = |rows: &[&[u32]]| {
        Frame::rebuild(4, rows.iter().map(|r| row(r)).collect(), &grant).map(|f| f.len())
    };
    assert_eq!(Ok(2), rebuilt(&[&[1, 2], &[1, 2]]));
    let mixed = Frame::rebuild(
        4,
        vec![row(&[1, 2]), vec![(1, Val::Int(5)), (3, Val::Int(3))]],
        &grant,
    )
    .expect("rows binding other variables rebuild");
    assert_eq!(
        [&Val::Int(1), &Val::Int(2), &Val::Int(5), &Val::Int(3)],
        [
            mixed.get(1, 0),
            mixed.get(2, 0),
            mixed.get(1, 1),
            mixed.get(3, 1)
        ]
    );
    drop(mixed);
    let mut live = Frame::unit(&grant);
    live.bind_one(0, Val::Int(0)).expect("it fits");
    live.bind_one(1, Val::Int(1)).expect("it fits");
    let held = grant.used();
    drop(live);
    let again = Frame::rebuild(4, vec![row(&[0, 1])], &grant).expect("the row rebuilds");
    assert_eq!(
        held,
        grant.used(),
        "a row's frame takes what it took before it waited"
    );
    drop(again);
    assert_eq!(Ok(0), rebuilt(&[]));
    for rows in [&[&[2, 1][..]][..], &[&[1, 1]], &[&[1], &[4]]] {
        assert_eq!(
            Err(Error::Corrupt(Rot::DeferredShape)),
            rebuilt(rows),
            "{rows:?}"
        );
    }
}

#[test]
fn printing_a_value_not_of_its_form_is_an_internal_error() {
    let printed =
        |what: Broken, is: &str| matches!(what, Broken::Print(e) if e.message.contains(is));
    let what = broken_op(
        Op::Text(TextOp::Print(Arc::new(Form::Base(Base::Text)))),
        &[Val::Int(1)],
    );
    assert!(printed(what, "is text"));
    let what = broken_op(
        Op::Text(TextOp::ToText(Arc::new(Form::Uuid))),
        &[Val::Int(1)],
    );
    assert!(printed(what, "is bytes"));
    let set = Form::Set {
        elem: Box::new(Form::Base(Base::I64)),
        nonempty: false,
    };
    let what = broken_op(Op::Text(TextOp::Print(Arc::new(set))), &[Val::Int(1)]);
    assert!(printed(what, "is a set"));
}

#[test]
fn an_ordered_result_prints_its_elements_in_its_order() {
    let set = Form::Set {
        elem: Box::new(Form::Base(Base::I64)),
        nonempty: false,
    };
    let listed = Val::List(Arc::from([Val::Int(3), Val::Int(1), Val::Int(2)]));
    assert_eq!(
        Ok(Val::text("[3, 1, 2]")),
        run(Op::Text(TextOp::Print(Arc::new(set))), &[listed])
    );
}

fn empty_schema() -> Committed {
    let file = parse_schema("module app\n", Options::default())
        .ok()
        .unwrap_or_else(|ds| panic!("the schema does not parse: {ds:?}"));
    let schema = build(&[(FileId::FIRST, file)])
        .unwrap_or_else(|ds| panic!("the schema does not build: {ds:?}"));
    check_schema(&schema).unwrap_or_else(|ds| panic!("the schema does not check: {ds:?}"));
    schema
}

#[test]
fn a_constant_written_out_twice_is_one_literal() {
    let schema = empty_schema();
    let mut terms = Terms::default();
    let text = Ty::Base(Base::Text);
    let mut b = Build::new(&schema, &mut terms);
    let c = b.constant(Const::Text("x".to_owned()), text.clone());
    let joined = b.prim(Prim::Concat, vec![c, c], text);
    let code = Compiler::new(&schema, &terms, &|| Ok(()))
        .code(joined)
        .expect("the code");
    assert_eq!(1, code.literals());
}

fn eval_term(schema: &Schema, terms: &Terms, t: Tm) -> Result<Val, Error> {
    let code = Compiler::new(schema, terms, &|| Ok(())).code(t)?;
    let shared = Shared::new(None, Arc::default());
    code.eval_one(&mut Frame::unheld(), &shared)
}

#[test]
fn evaluating_unreachable_is_an_internal_error() {
    let schema = empty_schema();
    let mut terms = Terms::default();
    let t = Build::new(&schema, &mut terms).unreachable(Ty::Base(Base::I64));
    assert_eq!(Broken::Unreachable, broken(eval_term(&schema, &terms, t)));
}

/// Returns `match s | False _ -> unreachable | True _ -> 1` over the `Bool` constructor `scrutinee`.
fn true_only_case(schema: &Schema, terms: &mut Terms, scrutinee: u32) -> Tm {
    let at = |ctors| Ty::Data {
        def: schema.prelude().bool(),
        args: Vec::new(),
        ctors,
    };
    let engine = schema.engine_ctors();
    let (no, yes) = (engine.bool_false().index(), engine.bool_true().index());
    let x = terms.var("x", at(Some(CtorSet::from([no]))));
    let y = terms.var("y", at(Some(CtorSet::from([yes]))));
    let mut b = Build::new(schema, terms);
    let s = b.ctor(scrutinee, Vec::new(), at(None));
    let dead = b.unreachable(Ty::Base(Base::I64));
    let one = b.constant(Const::Int(1), Ty::Base(Base::I64));
    b.case(
        s,
        vec![
            CaseArm {
                ctor: no,
                var: x,
                body: dead,
            },
            CaseArm {
                ctor: yes,
                var: y,
                body: one,
            },
        ],
        Ty::Base(Base::I64),
    )
}

#[test]
fn a_case_with_one_reachable_arm_takes_it_and_fails_on_another_constructor() {
    let schema = empty_schema();
    let ctors = schema.engine_ctors();
    let mut terms = Terms::default();
    let taken = true_only_case(&schema, &mut terms, ctors.bool_true().index());
    assert_eq!(Ok(Val::Int(1)), eval_term(&schema, &terms, taken));
    let missed = true_only_case(&schema, &mut terms, ctors.bool_false().index());
    assert_eq!(
        Broken::Unreachable,
        broken(eval_term(&schema, &terms, missed))
    );
}

#[test]
fn a_term_breaking_its_kind_s_typing_rule_is_refused_when_compiled() {
    let schema = empty_schema();
    let int = Ty::Base(Base::I64);
    let mut terms = Terms::default();
    let one = Build::new(&schema, &mut terms).constant(Const::Int(1), int.clone());
    let text = terms.add_ill_typed(Kind::Const(Const::Text("x".into())), int.clone());
    let negated = Build::new(&schema, &mut terms).prim(Prim::Neg, vec![text], int.clone());
    let mut cases = vec![(text, text), (negated, text)];
    for kind in [
        Kind::Reject(one),
        Kind::Key(one),
        Kind::If(one, one, one),
        Kind::Tag(one),
    ] {
        let t = terms.add_ill_typed(kind, int.clone());
        cases.push((t, t));
    }
    for (t, at) in cases {
        match Compiler::new(&schema, &terms, &|| Ok(())).code(t) {
            Err(Error::Internal(b)) => match *b {
                Broken::IllTyped(e) => assert_eq!(at, e.at(), "{t:?}"),
                other => panic!("{t:?} fails with {other:?}"),
            },
            other => panic!("{t:?} compiles to {other:?}"),
        }
    }
}

#[test]
fn an_accessor_of_a_mistyped_value_is_an_internal_error() {
    let one = Val::Int(1);
    let m = |want, found| Broken::Mistyped { want, found };
    assert_eq!(m("a Bool", one.clone()), broken(one.truth()));
    assert_eq!(m("a Bool", Val::tag(2)), broken(Val::tag(2).truth()));
    assert_eq!(m("a constructor value", one.clone()), broken(one.ctor_of()));
    assert_eq!(m("a value with fields", one.clone()), broken(one.fields()));
    assert_eq!(m("a set", one.clone()), broken(one.as_set()));
    assert_eq!(m("a Text", one.clone()), broken(one.as_text()));
    assert_eq!(
        m("an integer", Val::text("1")),
        broken(Val::text("1").int())
    );
}

#[test]
fn each_fault_is_the_prelude_constructor_of_its_name() {
    let schema = build(&[]).expect("the engine's declarations build");
    let def = schema.ty(schema.prelude().fault());
    assert_eq!(Fault::ALL.len(), def.ctors().len());
    for f in Fault::ALL {
        assert_eq!(f.name(), def.ctors()[f.ctor() as usize].name, "{f:?}");
    }
}

use std::sync::Arc;

use adtb_lang::check::check_schema;
use adtb_lang::parse::{Options, parse_schema};
use adtb_lang::schema::{Committed, build};
use adtb_lang::span::FileId;
use adtb_lang::types::{Base, Ctors, Fields, Ty};

use super::valid;
use crate::exec::{F32, F64, Val};

fn schema(text: &str) -> Committed {
    let file = parse_schema(text, Options::default())
        .ok()
        .expect("the fixture parses");
    let schema = build(&[(FileId(0), file)]).expect("the fixture builds");
    check_schema(&schema).expect("the fixture typechecks");
    schema
}

/// Returns each scalar type with a value of it and whether `valid` accepts the value.
fn scalar_cases() -> Vec<(Ty, Val, bool)> {
    let mut cases = Vec::new();
    for base in [Base::I8, Base::I16, Base::I32, Base::I64] {
        let (lo, hi) = base.int_range().unwrap();
        for n in [lo, hi] {
            cases.push((Ty::Base(base), Val::Int(n), true));
        }
        for n in [lo.checked_sub(1), hi.checked_add(1)].into_iter().flatten() {
            cases.push((Ty::Base(base), Val::Int(n), false));
        }
    }
    let limit = 10_i128.pow(38);
    let scalars = [
        (Base::Decimal(38), Val::Decimal(limit - 1), true),
        (Base::Decimal(0), Val::Decimal(1 - limit), true),
        (Base::Decimal(0), Val::Decimal(limit), false),
        (Base::Decimal(0), Val::Decimal(-limit), false),
        (Base::Decimal(0), Val::Decimal(i128::MIN), false),
        (Base::Date, Val::Date(0), true),
        (Base::Date, Val::Date(i32::MAX), false),
        (Base::Date, Val::Date(i32::MIN), false),
        (Base::Time, Val::Time(86_399_999_999), true),
        (Base::Time, Val::Time(86_400_000_000), false),
        (Base::Time, Val::Time(-1), false),
        (
            Base::ZonedDateTime,
            Val::Zoned {
                local: 0,
                zone: Arc::from("UTC"),
            },
            true,
        ),
        (
            Base::ZonedDateTime,
            Val::Zoned {
                local: 0,
                zone: Arc::from("Invalid/Zone"),
            },
            false,
        ),
        (Base::F32, Val::F32(F32::new(f32::NAN)), true),
        (Base::F64, Val::F64(F64::new(-0.0)), true),
        (Base::F32, Val::F64(F64::new(1.0)), false),
        (Base::Bytes, Val::Bytes(Arc::from([1])), true),
        (Base::Bytes, Val::SortKey(Arc::from([1])), false),
        (Base::Instant, Val::Instant(i64::MIN), true),
        (Base::DateTime, Val::DateTime(i64::MAX), true),
        (Base::Duration, Val::Duration(i64::MIN), true),
        (
            Base::Period,
            Val::Period {
                months: i32::MIN,
                days: i32::MAX,
            },
            true,
        ),
    ];
    cases.extend(scalars.into_iter().map(|(b, v, ok)| (Ty::Base(b), v, ok)));
    cases
}

/// Returns each type of a form other than a scalar with a value of it and whether `valid`
/// accepts the value.
fn form_cases(schema: &Committed) -> Vec<(Ty, Val, bool)> {
    let mut cases = Vec::new();
    let boolean = Ty::Data {
        def: schema.prelude().bool(),
        args: vec![],
        ctors: Some(vec![0]),
    };
    let tag = Ty::Tag(Box::new(boolean.clone()));
    let option = Ty::Data {
        def: schema.prelude().option(),
        args: vec![Ty::Base(Base::I8)],
        ctors: None,
    };
    let record = Ty::Record(Fields::new([
        ("a".into(), option.clone()),
        ("b".into(), boolean.clone()),
    ]));
    let nonempty = Ty::NonEmpty(Box::new(Ty::Base(Base::I8)));
    let sum = Ty::Sum {
        ctors: Ctors::new([
            ("A".into(), Fields::default()),
            (
                "B".into(),
                Fields::new([("number".into(), Ty::Base(Base::I8))]),
            ),
        ]),
        sel: Some(vec![1]),
    };
    cases.extend([
        (boolean.clone(), Val::bool(false), true),
        (boolean, Val::bool(true), false),
        (tag.clone(), Val::tag(0), true),
        (tag.clone(), Val::tag(1), false),
        (tag, Val::ctor(0, vec![Val::Int(1)]), false),
        (option.clone(), Val::some(Val::Int(127)), true),
        (option.clone(), Val::some(Val::Int(128)), false),
        (option, Val::ctor(1, vec![]), false),
        (
            record.clone(),
            Val::record(vec![Val::none(), Val::bool(false)]),
            true,
        ),
        (record.clone(), Val::record(vec![Val::none()]), false),
        (
            record,
            Val::record(vec![Val::none(), Val::bool(false), Val::Int(0)]),
            false,
        ),
        (nonempty.clone(), Val::empty_set(), false),
        (nonempty.clone(), Val::set([Val::Int(127)].into()), true),
        (nonempty.clone(), Val::set([Val::Int(128)].into()), false),
        (nonempty, Val::List(Arc::from([Val::Int(1)])), false),
        (
            Ty::Set(Box::new(Ty::Base(Base::I8))),
            Val::empty_set(),
            true,
        ),
        (Ty::Unit, Val::record(vec![]), true),
        (Ty::Unit, Val::tag(0), false),
        (sum.clone(), Val::ctor(1, vec![Val::Int(127)]), true),
        (sum.clone(), Val::tag(0), false),
        (sum.clone(), Val::ctor(1, vec![Val::Int(128)]), false),
        (sum, Val::ctor(1, vec![]), false),
    ]);
    for ty in [
        Ty::Param(0),
        Ty::Change,
        Ty::Fn(Box::new(Ty::Unit), Box::new(Ty::Unit)),
        Ty::Group(Box::new(Ty::Unit), Box::new(Ty::Unit)),
    ] {
        cases.push((ty, Val::record(vec![]), false));
    }
    cases
}

/// `valid` accepts a value of each type form exactly when it is of that type: each scalar at and
/// past its bounds, constructor restrictions, exact record fields, nonempty sets and anonymous
/// sums, and no value of a type no value holds.
#[test]
fn valid_accepts_exactly_the_values_of_each_type() {
    let schema = crate::catalog::engine_schema();
    let wrong: Vec<String> = (scalar_cases().into_iter())
        .chain(form_cases(&schema))
        .filter(|(ty, value, ok)| valid(&schema, ty, value) != *ok)
        .map(|(ty, value, ok)| format!("{ty:?} {value:?}: want {ok}"))
        .collect();
    assert_eq!(Vec::<String>::new(), wrong);
}

#[test]
fn shared_value_dags_are_validated_without_expanding_every_path() {
    let mut text = "module app\ntype T0 ordered = { leaf: I8 }\n".to_owned();
    let mut value = Val::ctor(0, vec![Val::Int(127)]);
    let mut other = Val::ctor(0, vec![Val::Int(127)]);
    for level in 1..=30 {
        let previous = level - 1;
        text.push_str(&format!(
            "type T{level} ordered = {{ left: T{previous}, right: T{previous} }}\n"
        ));
        value = Val::ctor(0, vec![value.clone(), value]);
        other = Val::ctor(0, vec![other.clone(), other]);
    }
    let schema = schema(&text);
    let module = schema.module_named("app").unwrap();
    let ty = Ty::Data {
        def: schema.module(module).types["T30"],
        args: vec![],
        ctors: None,
    };
    assert!(valid(&schema, &ty, &value));
    let span = Ty::Data {
        def: schema.prelude().span(),
        args: vec![ty],
        ctors: None,
    };
    assert!(valid(&schema, &span, &Val::ctor(0, vec![value, other])));
}

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::once;

use adtb::{
    CallOptions, Database, Error, Log, OpenOptions, Registration, RejectReason, TxnOptions, Value,
};
use adtb_sim::SimRuntime;

use adtb_simkit::open::options;
use api::result;

fn principal_db(rt: SimRuntime, declarations: &str, field: &str) -> Database<SimRuntime> {
    let schema = format!(
        "module identity\nadd module identity\n{declarations}\nadd type Principal = EndUser {{ {field} }} | Service {{ name: Text }} | Anonymous\n"
    );
    open::opened(
        &rt,
        "principal.adt",
        &Log::new([schema]),
        &OpenOptions {
            registrations: vec![Registration::new(
                "principal",
                "import identity\nquery me () -> Principal = caller",
            )],
            ..options(2)
        },
    )
}

#[test]
fn a_custom_root_principal_registers_without_a_module_import() {
    once(431, |rt| {
        let db = Database::open_in(
            rt,
            "root-principal.adt",
            &Log::new([
                "module identity\nadd module identity\nadd type Principal = EndUser { level: I8 } | Service { name: Text } | Anonymous",
            ]),
            &OpenOptions {
                registrations: vec![Registration::new(
                    "principal",
                    "query me () -> Principal = caller",
                )],
                ..options(2)
            },
        )
        .expect("the root principal resolves without an import");
        let schema = db.schema();
        assert_eq!(1024, schema.ids().type_id(schema.principal).unwrap().raw());
        for (ctor, id) in [("EndUser", 1025), ("Service", 1026), ("Anonymous", 1027)] {
            assert_eq!(
                id,
                schema
                    .ids()
                    .ctor_id(schema.ty(schema.principal).ctor_named(ctor).unwrap())
                    .unwrap()
                    .raw()
            );
        }
        accepted_by_every_entry(&db, Value::Int(127));
    });
}

#[test]
fn root_principal_constructors_and_functions_resolve_with_unrelated_imports() {
    once(432, |rt| {
        let db = Database::open_in(
            rt,
            "root-contexts.adt",
            &Log::new([
                "module identity\nadd module identity\nadd type Principal = EndUser { level: I8 } | Service { name: Text } | Anonymous\nadd module consumer",
                "module consumer\ndefine fn me () -> Principal = caller",
            ]),
            &OpenOptions {
                registrations: vec![
                    Registration::new("principal", "import consumer\nquery me () -> Principal = caller"),
                    Registration::new("identity", "import identity\nquery me () -> Principal = caller"),
                    Registration::new("constructors", "query end_user () -> Principal = Principal.EndUser { level: 127 }\nquery anonymous () -> Principal = Anonymous\nquery level () -> I8 = match caller | Principal.EndUser e -> e.level | Service _ -> 0 | Anonymous -> -1"),
                ],
                ..options(2)
            },
        ).expect("Principal resolves in every root context");
        accepted_by_every_entry(&db, Value::Int(127));
        let asserted = assertion(&db, Value::Int(127));
        let opts = CallOptions {
            assert: Some(asserted.clone()),
            ..CallOptions::default()
        };
        assert_eq!(
            vec![asserted.clone()],
            values(db.query_text("consumer::me()", &[], &opts).unwrap().items)
        );
        assert_eq!(
            vec![asserted.clone()],
            values(
                db.query_text("Principal.EndUser { level: 127 }", &[], &opts)
                    .unwrap()
                    .items
            )
        );
        for (family, ordinal, expected) in [
            ("identity", 1, asserted.clone()),
            ("constructors", 1, asserted),
            (
                "constructors",
                2,
                Value::tag(
                    db.schema()
                        .ty(db.schema().principal)
                        .ctor_index("Anonymous")
                        .unwrap(),
                ),
            ),
            ("constructors", 3, Value::Int(127)),
        ] {
            let adtb::Called::Rows(rows) = db
                .registered(family)
                .unwrap()
                .call(ordinal, &[], &opts)
                .unwrap()
            else {
                panic!("the query returns rows");
            };
            assert_eq!(
                vec![expected],
                rows.value.collect::<Result<Vec<_>, _>>().unwrap(),
                "{family}::{ordinal}"
            );
        }
    });
}

#[test]
fn the_default_root_principal_keeps_its_fixed_ids_without_imports() {
    once(433, |rt| {
        let db = Database::open_in(
            rt,
            "default-principal.adt",
            &Log::new(["module identity\nadd module identity"]),
            &OpenOptions {
                registrations: vec![Registration::new(
                    "principal",
                    "query me () -> Principal = caller",
                )],
                ..options(2)
            },
        )
        .unwrap();
        let schema = db.schema();
        assert_eq!(37, schema.ids().type_id(schema.principal).unwrap().raw());
        for (ctor, id) in [("EndUser", 38), ("Service", 39), ("Anonymous", 40)] {
            assert_eq!(
                id,
                schema
                    .ids()
                    .ctor_id(schema.ty(schema.principal).ctor_named(ctor).unwrap())
                    .unwrap()
                    .raw()
            );
        }
        accepted_by_every_entry(&db, Value::text("user"));
    });
}

fn assertion(db: &Database<SimRuntime>, field: Value) -> Value {
    let end_user = db
        .schema()
        .ty(db.schema().principal)
        .ctor_index("EndUser")
        .unwrap();
    Value::ctor(end_user, vec![field])
}

fn outcomes(db: &Database<SimRuntime>, assertion: Value) -> [Result<(), Error>; 3] {
    let opts = CallOptions {
        assert: Some(assertion.clone()),
        ..CallOptions::default()
    };
    [
        db.query_text("caller", &[], &opts).map(|_| ()),
        db.registered("principal")
            .unwrap()
            .call(1, &[], &opts)
            .map(|_| ()),
        db.begin(&TxnOptions {
            assert: Some(assertion),
            ..TxnOptions::default()
        })
        .map(|_| ()),
    ]
}

/// Assert that an ad hoc call, a registered call and a Begin each refuse the principal whose
/// one field is `field` as no value of the schema's `Principal`.
#[track_caller]
fn refused_by_every_entry(db: &Database<SimRuntime>, field: Value) {
    let detail = "an asserted principal is a value of the schema's `Principal`";
    let invalid = Error::Rejected {
        reason: RejectReason::Invalid {
            detail: detail.to_owned(),
        },
    };
    for got in outcomes(db, assertion(db, field)) {
        adtb_testkit::refused_as(got, &invalid, detail);
    }
}

fn values(mut results: Vec<adtb::DynRows>) -> Vec<Value> {
    assert_eq!(1, results.len());
    results.remove(0).collect::<Result<_, _>>().unwrap()
}

fn accepted_by_every_entry(db: &Database<SimRuntime>, field: Value) {
    let asserted = assertion(db, field);
    let opts = CallOptions {
        assert: Some(asserted.clone()),
        ..CallOptions::default()
    };
    assert_eq!(
        vec![asserted.clone()],
        values(db.query_text("caller", &[], &opts).unwrap().items)
    );
    let adtb::Called::Rows(rows) = db
        .registered("principal")
        .unwrap()
        .call(1, &[], &opts)
        .unwrap()
    else {
        panic!("the caller query returns rows");
    };
    assert_eq!(
        vec![asserted.clone()],
        rows.value.collect::<Result<Vec<_>, _>>().unwrap()
    );
    let mut transaction = db
        .begin(&TxnOptions {
            assert: Some(asserted.clone()),
            ..TxnOptions::default()
        })
        .unwrap();
    assert_eq!(
        vec![asserted],
        values(
            transaction
                .query_text("caller", &[], &adtb::TxnCallOptions::default())
                .unwrap()
        )
    );
    transaction.rollback().unwrap();
}

#[test]
fn an_out_of_range_asserted_integer_is_invalid_at_every_entry() {
    once(421, |rt| {
        let db = principal_db(rt, "", "level: I8");
        refused_by_every_entry(&db, Value::Int(256));
    });
}

#[test]
fn a_nested_nullary_constructor_with_fields_is_an_invalid_assertion() {
    once(422, |rt| {
        let db = principal_db(rt, "", "ready: Bool");
        refused_by_every_entry(&db, Value::ctor(0, vec![Value::Int(7)]));
    });
}

#[test]
fn text_construction_normalizes_canonical_equivalents() {
    assert_eq!(Value::text("\u{e9}"), Value::text("e\u{301}"));
}

#[test]
fn valid_integer_limits_and_anonymous_and_owner_controls_remain_accepted() {
    once(423, |rt| {
        let db = principal_db(rt, "", "level: I8");
        accepted_by_every_entry(&db, Value::Int(-128));
        accepted_by_every_entry(&db, Value::Int(127));
        let schema = db.schema();
        let principal = schema.ty(schema.principal);
        let anonymous = Value::tag(principal.ctor_index("Anonymous").unwrap());
        assert!(outcomes(&db, anonymous).iter().all(Result::is_ok));
        let expected = Value::ctor(
            principal.ctor_index("Service").unwrap(),
            vec![Value::text("owner")],
        );
        assert_eq!(
            vec![expected],
            values(
                db.query_text("caller", &[], &CallOptions::default())
                    .unwrap()
                    .items
            )
        );
    });
}

#[test]
fn service_assertion_denial_precedes_nested_field_validation() {
    once(424, |rt| {
        let db = principal_db(rt, "", "level: I8");
        let service = db
            .schema()
            .ty(db.schema().principal)
            .ctor_index("Service")
            .unwrap();
        let denied = Error::Rejected {
            reason: RejectReason::Denied {
                detail: "a service principal is the role the handle acts as; it is never asserted"
                    .to_owned(),
            },
        };
        for got in outcomes(&db, Value::ctor(service, vec![Value::Int(7)])) {
            adtb_testkit::refused_as(
                got,
                &denied,
                "denied: a service principal is the role the handle acts as; it is never asserted",
            );
        }
    });
}

#[test]
fn text_construction_canonicalizes_but_raw_noncanonical_assertions_are_refused() {
    once(425, |rt| {
        let db = principal_db(rt, "", "name: Text");
        accepted_by_every_entry(&db, Value::text("e\u{301}"));
        refused_by_every_entry(&db, Value::Text(std::sync::Arc::from("e\u{301}")));
    });
}

#[test]
fn shared_headers_generic_fields_and_exact_arities_are_validated() {
    once(426, |rt| {
        let db = principal_db(
            rt,
            "add type Envelope a { code: I16 } = Wrap { value: Option a }",
            "payload: Envelope I8",
        );
        let wrap = |code, value| Value::ctor(0, vec![Value::Int(code), value]);
        accepted_by_every_entry(&db, wrap(32767, Value::some(Value::Int(127))));
        refused_by_every_entry(&db, wrap(32768, Value::some(Value::Int(127))));
        refused_by_every_entry(&db, wrap(1, Value::some(Value::Int(128))));
        refused_by_every_entry(&db, Value::ctor(0, vec![Value::none()]));
        refused_by_every_entry(
            &db,
            Value::ctor(0, vec![Value::Int(1), Value::none(), Value::Int(2)]),
        );
    });
}

#[test]
fn newtype_predicates_remain_write_only_while_representations_are_checked() {
    once(427, |rt| {
        let declarations = "add type Positive = new I8 where self > 0\nadd type Item = { id: Key items, number: Positive }\nadd relation items : Item key id generate sequence";
        let db = principal_db(rt, declarations, "number: Positive");
        accepted_by_every_entry(&db, Value::Int(-1));
        refused_by_every_entry(&db, Value::Int(128));
        let violated = Error::Rejected {
            reason: RejectReason::Violated {
                constraint: "identity::Positive.domain".to_owned(),
                report: adtb::Report::of_rows(vec![Value::Int(-1)]),
                redacted: 0,
            },
        };
        adtb_testkit::refused_as(
            db.query_text(
                "insert identity::items { number: identity::Positive(-1) }",
                &[],
                &CallOptions::default(),
            ),
            &violated,
            "constraint `identity::Positive.domain` is violated by 1 row",
        );
        let opts = CallOptions {
            assert: Some(assertion(&db, Value::Int(128))),
            ..CallOptions::default()
        };
        let invalid = Error::Rejected {
            reason: RejectReason::Invalid {
                detail: "an asserted principal is a value of the schema's `Principal`".to_owned(),
            },
        };
        adtb_testkit::refused_as(
            db.query_text(
                "insert identity::items { number: identity::Positive(1) }",
                &[],
                &opts,
            ),
            &invalid,
            "an asserted principal is a value of the schema's `Principal`",
        );
        assert_eq!(
            vec![Value::Int(0)],
            result(&db, "count(i for i in identity::items)")
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        );
    });
}

#[test]
fn key_shape_validation_does_not_authorize_or_require_a_target_row() {
    once(428, |rt| {
        let declarations = "add type Member = { id: Key members, name: Text }\nadd relation members : Member key id generate sequence";
        let db = principal_db(rt, declarations, "member: Key members");
        accepted_by_every_entry(&db, Value::Int(999));
        refused_by_every_entry(&db, Value::text("999"));
    });
}

#[test]
fn spans_require_valid_ordered_endpoints_and_dates_keep_their_range() {
    once(429, |rt| {
        let db = principal_db(rt, "", "during: Span I8");
        accepted_by_every_entry(&db, Value::ctor(0, vec![Value::Int(-1), Value::Int(1)]));
        refused_by_every_entry(&db, Value::ctor(0, vec![Value::Int(2), Value::Int(1)]));
        refused_by_every_entry(&db, Value::ctor(0, vec![Value::Int(-129), Value::Int(1)]));
    });
    once(430, |rt| {
        let db = principal_db(rt, "", "at: Date");
        accepted_by_every_entry(&db, Value::Date(0));
        refused_by_every_entry(&db, Value::Date(i32::MAX));
    });
}

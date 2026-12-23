use super::*;
use crate::ranks::RankedLock;

fn row(id: i64, name: &str, family: &str) -> Row {
    Row {
        id,
        header: Header {
            name: name.to_owned(),
            family: family.to_owned(),
            version: "1".to_owned(),
            pins: 1,
            hash: String::new(),
            catalog: None,
            edition: EDITION.to_owned(),
            lease: None,
            hides_new: false,
            priority: exec::Priority::Regular,
            share: Share::default(),
        },
        owner: "owner".to_owned(),
        renewed: 0,
        state: State::Active,
        latched: false,
    }
}

#[test]
fn a_file_recording_no_family_owners_gives_the_schema_owner_every_family_it_holds() {
    let mut stored = Stored::default();
    for (id, name, family) in [
        (1, "web-1", "web"),
        (2, "web-2", "web"),
        (3, "ios-1", "ios"),
    ] {
        stored
            .bundles
            .insert(name.to_owned(), row(id, name, family));
    }
    assert_eq!(
        vec![
            Fact::Deployed,
            Fact::Family("ios".to_owned(), OWNER_ID),
            Fact::Family("web".to_owned(), OWNER_ID),
        ],
        legacy(&stored)
    );
    assert!(stored.deployed.registered.is_empty());
    stored.deployed.record(&legacy(&stored));
    assert_eq!(Vec::<Fact>::new(), legacy(&stored));
}

/// A wait for the bundle writer lock panics, naming both locks, while the thread holds a lock of
/// its rank or any rank above it.
#[test]
fn the_bundle_writer_waited_for_at_or_under_a_higher_rank_panics() {
    let ranks = RankedLock::ALL;
    let writer = RankedLock::BundleWriter;
    let at = ranks
        .iter()
        .position(|&l| l == writer)
        .expect("the bundle writer lock is ranked");
    let mut sim = adtb_sim::Sim::new(1, adtb_sim::Config::default());
    let outcome = sim.run(|rt| {
        let stored = StoredLock::new(Stored::default());
        let mut want = Vec::new();
        let mut got = Vec::new();
        for held in &ranks[at..] {
            let _held = held.rank().hold();
            want.push(crate::ranks::broken(writer.name(), held.name()));
            got.push(crate::ranks::order_broken(|| {
                drop(stored.write(&rt, OwnThread::current()));
            }));
        }
        adtb_testkit::profile::assert_reached("a rank at or above the writer's", got.len(), 1);
        assert_eq!(want, got);
    });
    assert_eq!(adtb_sim::Outcome::Finished, outcome);
}

mod codecs {
    use adtb_lang::ids::{CatCtorId, engine_ctor as k};
    use adtb_lang::schema::ctor;
    use adtb_lang::schema::{self, ENGINE_SRC, Schema};

    use crate::catalog::testing::{Sample, Sampled, position, row, tag};
    use crate::catalog::{Codec, Rot, engine_schema};
    use crate::key::Value;

    use super::super::{CallRow, Callable, Header, Registered, Row, State};
    use crate::exec;

    const SECOND: i64 = 1_000_000;

    fn some(v: Value) -> Value {
        Value::Sum {
            ctor: ctor::SOME,
            fields: vec![v],
        }
    }

    fn none() -> Value {
        Value::Sum {
            ctor: ctor::NONE,
            fields: Vec::new(),
        }
    }

    fn truth(b: bool) -> Value {
        Value::Sum {
            ctor: ctor::bool(b),
            fields: Vec::new(),
        }
    }

    /// One bundle row's variable parts: its state, priority, catalog, lease and hides_new.
    struct Case {
        state: (CatCtorId, Option<i64>),
        priority: CatCtorId,
        catalog: Option<i64>,
        lease: Option<i64>,
        hides_new: bool,
    }

    /// Returns the stored row of `case` in `schema`, its fields otherwise `overrides` or fixed.
    fn bundle(schema: &Schema, case: &Case, overrides: &[(&str, Value)]) -> Vec<Value> {
        let codec = Codec::<Row>::new(schema);
        let at = (codec.relation(), position(schema, &codec, k::BUNDLE));
        let mut fields = bundle_fields(schema, case);
        for (name, v) in overrides {
            fields
                .iter_mut()
                .find(|(n, _)| n == name)
                .expect("an override names a field")
                .1 = v.clone();
        }
        row(schema, at.0, at.1, &fields)
    }

    /// Returns the fields of the stored row of `case` in `schema` by name.
    fn bundle_fields(schema: &Schema, case: &Case) -> Vec<(&'static str, Value)> {
        let codec = Codec::<Row>::new(schema);
        let at = (codec.relation(), position(schema, &codec, k::BUNDLE));
        let opt = |v: Option<Value>| v.map_or_else(none, some);
        vec![
            ("id", Value::I64(4)),
            ("name", Value::Text("web-2".into())),
            ("family", Value::Text("web".into())),
            ("owner", Value::Text("ops".into())),
            ("pins", Value::I64(3)),
            ("hash", Value::Bytes(vec![0xab, 0x01])),
            ("edition", Value::Text("2026-10".into())),
            ("catalog", opt(case.catalog.map(Value::I64))),
            ("hides_new", truth(case.hides_new)),
            ("lease", opt(case.lease.map(Value::Duration))),
            ("renewed", Value::Instant(77)),
            (
                "priority",
                tag(schema, at, "priority", case.priority, Vec::new()),
            ),
            ("memory_share", none()),
            ("workers", none()),
            (
                "state",
                tag(
                    schema,
                    at,
                    "state",
                    case.state.0,
                    case.state.1.map(Value::Instant).into_iter().collect(),
                ),
            ),
        ]
    }

    fn expected(state: State, priority: exec::Priority, case: &Case) -> Row {
        Row {
            id: 4,
            header: Header {
                name: "web-2".into(),
                family: "web".into(),
                version: "2".into(),
                pins: 3,
                hash: "ab01".into(),
                catalog: case
                    .catalog
                    .map(|c| u64::try_from(c).expect("a sample catalog")),
                edition: "2026-10".into(),
                lease: case.lease,
                hides_new: case.hides_new,
                priority,
                share: crate::write::Share::default(),
            },
            owner: "ops".into(),
            renewed: 77,
            state,
            latched: false,
        }
    }

    impl Sampled for Row {
        fn samples(schema: &Schema) -> Vec<Sample<Row>> {
            let cases = [
                (
                    Case {
                        state: (k::BUNDLE_ACTIVE, None),
                        priority: k::PRIORITY_AD_HOC,
                        catalog: Some(9),
                        lease: Some(5 * SECOND),
                        hides_new: true,
                    },
                    State::Active,
                    exec::Priority::AdHoc,
                ),
                (
                    Case {
                        state: (k::BUNDLE_SUPERSEDED, Some(11)),
                        priority: k::PRIORITY_BACKGROUND,
                        catalog: None,
                        lease: None,
                        hides_new: false,
                    },
                    State::Superseded(11),
                    exec::Priority::Background,
                ),
                (
                    Case {
                        state: (k::BUNDLE_RETIRED, Some(12)),
                        priority: k::PRIORITY_REGULAR,
                        catalog: Some(0),
                        lease: None,
                        hides_new: true,
                    },
                    State::Retired(12),
                    exec::Priority::Regular,
                ),
            ];
            cases
                .into_iter()
                .map(|(case, state, priority)| {
                    let want = expected(state, priority, &case);
                    (k::BUNDLE, bundle_fields(schema, &case), want)
                })
                .collect()
        }
    }

    impl Sampled for Registered {
        fn samples(_: &Schema) -> Vec<Sample<Registered>> {
            [
                (k::REGISTERED_QUERY, Callable::Query, 8),
                (k::REGISTERED_TXN, Callable::Txn, 9),
                (k::REGISTERED_IMPORTED_FN, Callable::Fn, 10),
            ]
            .into_iter()
            .map(|(id, kind, n)| {
                let name = format!("q{n}");
                let fields = vec![
                    ("id", Value::I64(n)),
                    ("bundle", Value::I64(n + 100)),
                    ("name", Value::Text(name.clone())),
                    (
                        "ordinal",
                        Value::I32(i32::try_from(n).expect("a small ordinal") + 200),
                    ),
                    ("signature", Value::Text(format!("{name} : I64"))),
                    ("text", Value::Text(format!("query {name} = 1"))),
                ];
                let want = Registered {
                    id: n,
                    bundle: n + 100,
                    call: CallRow {
                        kind,
                        name: name.clone(),
                        ordinal: n + 200,
                        signature: format!("{name} : I64"),
                        text: format!("query {name} = 1"),
                    },
                };
                (id, fields, want)
            })
            .collect()
        }
    }

    fn active() -> Case {
        Case {
            state: (k::BUNDLE_ACTIVE, None),
            priority: k::PRIORITY_REGULAR,
            catalog: None,
            lease: None,
            hides_new: false,
        }
    }

    /// Returns the refusal of the bundle row of `active` with `overrides`.
    fn refusal(overrides: &[(&str, Value)]) -> Result<Row, Rot> {
        let schema = engine_schema();
        let codec = Codec::<Row>::new(&schema);
        let at = position(&schema, &codec, k::BUNDLE);
        codec.decode(at, &bundle(&schema, &active(), overrides))
    }

    fn damage(detail: &str) -> Rot {
        Rot::CatalogRow {
            row: "catalog::bundles.Bundle".into(),
            detail: detail.into(),
        }
    }

    /// A bundle row or a registered call row whose field does not hold what its relation declares
    /// is refused as damage naming the row and the field, and the refusal reads as its text.
    #[test]
    fn a_bundle_or_call_row_of_another_shape_is_refused_as_damage() {
        let name = |n: &str| Value::Text(n.into());
        let text = some(Value::Text("x".into()));
        let schema = engine_schema();
        let codec = Codec::<Row>::new(&schema);
        let at = (codec.relation(), position(&schema, &codec, k::BUNDLE));
        let bare = tag(&schema, at, "state", k::BUNDLE_SUPERSEDED, Vec::new());
        let Value::Sum {
            ctor: superseded, ..
        } = &bare
        else {
            panic!("a tag is a sum");
        };
        let past = Value::Sum {
            ctor: 3,
            fields: Vec::new(),
        };
        let bare_state = format!("holds constructor {superseded} of () in field `state`");
        let bundles: [(&str, Value, &str); 11] = [
            (
                "name",
                name("web"),
                "names `web`, not a bundle name of a family, a hyphen and a version",
            ),
            (
                "name",
                name("web-x"),
                "names `web-x`, not a bundle name of a family, a hyphen and a version",
            ),
            (
                "family",
                name("ios"),
                "names bundle `web-2` under family `ios`, not `web`",
            ),
            ("hides_new", Value::I64(1), "holds 1 in field `hides_new`"),
            (
                "catalog",
                text.clone(),
                "holds constructor 1 of (`x`) in field `catalog`",
            ),
            (
                "lease",
                text,
                "holds constructor 1 of (`x`) in field `lease`",
            ),
            ("pins", Value::I64(-1), "holds -1 in field `pins`"),
            (
                "catalog",
                some(Value::I64(-1)),
                "holds constructor 1 of (-1) in field `catalog`",
            ),
            ("state", Value::I64(3), "holds 3 in field `state`"),
            (
                "priority",
                past,
                "holds constructor 3 of () in field `priority`",
            ),
            ("state", bare, &bare_state),
        ];
        let mut wrong = Vec::new();
        for (field, value, detail) in bundles {
            let want = damage(detail);
            let shown = format!("a row of catalog::bundles.Bundle {detail}");
            let got = refusal(&[(field, value.clone())]);
            if got != Err(want.clone()) || want.to_string() != shown {
                wrong.push(format!("{field} = {value:?}: {got:?}, {want}"));
            }
        }
        let calls = Codec::<Registered>::new(&schema);
        let past_calls = Rot::CatalogRow {
            row: "catalog::registered".into(),
            detail: "has no constructor at position 3".into(),
        };
        assert_eq!(
            "a row of catalog::registered has no constructor at position 3",
            past_calls.to_string()
        );
        assert_eq!(Err(past_calls), calls.decode(3, &[Value::I64(1)]));
        assert_eq!(Vec::<String>::new(), wrong);
    }

    /// A codec whose nested sum lists payload types or constructors other than the engine's
    /// declarations state does not build, panicking naming the constructor and the field.
    #[test]
    fn a_codec_listing_a_nested_sum_other_than_declared_does_not_build() {
        let declared =
            "type BundleState = Active | Superseded { at: Instant } | Retired { at: Instant }";
        let edits = [
            (
                "type BundleState = Active | Superseded { at: I64 } | Retired { at: Instant }",
                "the codec of catalog::bundles lists the payload of constructor 170 of field `state`",
            ),
            (
                "type BundleState = Active | Superseded { at: Instant }",
                "assertion `left == right` failed: the codec of catalog::bundles lists the \
                 constructors of field `state` of constructor 173\n  \
                 left: [CatCtorId(169), CatCtorId(170), CatCtorId(171)]\n \
                 right: [CatCtorId(169), CatCtorId(170)]",
            ),
        ];
        for (edited, want) in edits {
            let text = ENGINE_SRC.replace(declared, edited);
            let schema = schema::build_engine_from(&text).expect("the edited catalog builds");
            let build = std::panic::AssertUnwindSafe(|| drop(Codec::<Row>::new(&schema)));
            let built = std::panic::catch_unwind(build);
            let got = built.err().and_then(|p| match p.downcast::<String>() {
                Ok(s) => Some(*s),
                Err(p) => p.downcast::<&str>().ok().map(|s| (*s).to_owned()),
            });
            assert_eq!(Some(want), got.as_deref(), "{edited}");
        }
    }
}

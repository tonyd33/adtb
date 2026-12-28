use super::*;
use crate::ids::{
    CatConstraintId, CatFunctionId, CatIndexId, CatRelId, CatSetId, CatTypeId, Rule, SetId, Slot,
};
use crate::parse::{Options, parse_schema};

const RUNNING: &str = r"
module auth
type User = { id: Key users, name: Text }
type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
relation users : User key id generate sequence
relation identities : Identity
  key id generate uuidv7
  unique (email) in EmailPass
  unique (gid) in Google
set OAuth of identities = Google
fn display_name (i: Identity) -> Text = match i
  | EmailPass e -> e.email
  | Google g    -> g.gid
";

fn build_src(srcs: &[&str]) -> Result<Committed, Vec<String>> {
    let files: Vec<(FileId, ast::SchemaFile)> = srcs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (
                FileId::at(i),
                parse_schema(s, Options::default()).ok().unwrap(),
            )
        })
        .collect();
    build(&files).map_err(|ds| ds.into_iter().map(|d| d.diag.message).collect())
}

fn module(body: &str) -> String {
    format!("module m\n{body}")
}

/// Returns `ctor` in upper case with `_` between its words: `HalfEven` as `HALF_EVEN`.
fn shouted(ctor: &str) -> String {
    let mut out = String::new();
    for (i, ch) in ctor.chars().enumerate() {
        if i > 0 && ch.is_uppercase() {
            out.push('_');
        }
        out.extend(ch.to_uppercase());
    }
    out
}

#[test]
fn every_prelude_constructor_constant_is_named_for_its_constructor_at_its_parsed_position() {
    let s = build_src(&[]).unwrap();
    let mut unmatched: BTreeSet<(&str, &str)> =
        ctor::NAMED.iter().map(|&(_, t, c, _)| (t, c)).collect();
    for (name, &def) in &s.module(PRELUDE).types {
        for (at, c) in s.ty(def).ctors().iter().enumerate() {
            let Some(&(constant, t, n, pos)) = ctor::NAMED
                .iter()
                .find(|&&(_, t, n, _)| t == name && n == c.name)
            else {
                continue;
            };
            assert_eq!(shouted(n), constant, "the constant of `{t}.{n}`");
            assert_eq!(at as u32, pos, "`{t}.{n}` is at {at}");
            unmatched.remove(&(t, n));
        }
    }
    assert_eq!(BTreeSet::new(), unmatched);
}

#[test]
fn ordered_requirements_use_the_instantiation_and_current_parameter_context() {
    let schema = build_src(&[&module(
        "type Last a b ordered = { value: b }\ntype Phantom a = new I64",
    )])
    .unwrap();
    let m = schema.module_named("m").unwrap();
    let last = schema.module(m).types["Last"];
    let at_zero = Ty::Data {
        def: last,
        args: vec![Ty::Base(Base::Period), Ty::Param(0)],
        ctors: None,
    };
    assert!(is_ordered_with(&schema, &at_zero, &|index| index == 0));
    assert!(!is_ordered_with(&schema, &at_zero, &|_| false));
    assert!(is_ordered_with(&schema, &at_zero, &|_| true));
    let at_one = Ty::Data {
        def: last,
        args: vec![Ty::Param(0), Ty::Param(1)],
        ctors: None,
    };
    assert!(is_ordered_with(&schema, &at_one, &|index| index == 1));
    assert!(!is_ordered_with(&schema, &at_one, &|index| index == 0));
    assert!(!is_ordered(
        &schema,
        &Ty::Data {
            def: last,
            args: vec![Ty::Base(Base::I8), Ty::Base(Base::Period)],
            ctors: None,
        }
    ));
    assert!(is_ordered(
        &schema,
        &Ty::Data {
            def: schema.module(m).types["Phantom"],
            args: vec![Ty::Base(Base::Period)],
            ctors: None,
        }
    ));
}

#[test]
fn a_tag_is_ordered_as_its_sum_is_and_an_empty_record_and_unit_are_not() {
    let stage = |ordered: &str| {
        let schema = build_src(&[&module(&format!("type Stage{ordered} = A | B"))]).unwrap();
        let m = schema.module_named("m").unwrap();
        let ty = Ty::Data {
            def: schema.module(m).types["Stage"],
            args: Vec::new(),
            ctors: None,
        };
        let tag = Ty::Tag(Box::new(ty.clone()));
        (is_ordered(&schema, &ty), is_ordered(&schema, &tag))
    };
    assert_eq!((true, true), stage(" ordered"));
    assert_eq!((false, false), stage(""));
    let schema = build_src(&[&module("type Stage ordered = A | B")]).unwrap();
    assert!(!is_ordered(&schema, &Ty::Record(Fields::new([]))));
    assert!(!is_ordered(&schema, &Ty::Unit));
}

#[test]
fn ordered_keys_require_an_ordered_representation() {
    let schema = build_src(&[&module(
        "type Root = { id: Key roots }\nrelation roots : Root key id\ntype Calendar = { id: Period }\nrelation calendars : Calendar key id",
    )])
    .unwrap();
    for (name, ordered) in [("roots", true), ("calendars", false)] {
        assert_eq!(
            ordered,
            is_ordered(
                &schema,
                &Ty::Key {
                    rel: RelRef::Declared(relation(&schema, name)),
                    ctors: KeyCtors::All,
                }
            ),
            "{name}"
        );
    }
}

/// No user file names a module the prelude or the engine declares.
#[test]
fn a_module_the_engine_source_declares_is_an_engine_module_no_user_file_may_name() {
    let engine =
        format!("{ENGINE_SRC}\ntype Probe = {{ id: I64 }}\nrelation ops::probes : Probe key id\n");
    let user = parse_schema("module ops\ntype A = { k: I64 }\n", Options::default())
        .ok()
        .unwrap();
    let got = build_over(
        &BuiltIn::new(PRELUDE_SRC, &engine),
        &[(FileId::FIRST, Arc::new(user))],
        &[],
    )
    .map(drop)
    .map_err(|ds| ds.into_iter().map(|d| d.diag.message).collect::<Vec<_>>());
    assert_eq!(Err(vec!["no module may be named `ops`".to_owned()]), got);
}

#[test]
fn every_engine_relation_is_of_an_engine_module_and_volatile_exactly_in_sys() {
    let s = build_src(&[]).unwrap();
    for r in &s.relations {
        let module = s.module(r.module);
        assert_eq!(
            (true, module.name == "sys"),
            (module.engine, r.volatile),
            "{}::{}",
            module.name,
            r.name
        );
    }
}

fn type_id(s: &Schema, name: &str) -> TypeId {
    TypeId(s.types.iter().position(|t| t.name == name).expect("a type") as u32)
}

fn rel_id(s: &Schema, module: &str, name: &str) -> RelId {
    let m = s.module_named(module).expect("a module");
    match s.module(m).values.get(name) {
        Some(&ValueDef::Relation(r)) => r,
        _ => panic!("no relation `{module}::{name}`"),
    }
}

#[test]
fn declarations_take_ids_in_declaration_order_from_1024() {
    let s = build_src(&[RUNNING]).unwrap();
    let user = type_id(&s, "User");
    let identity = type_id(&s, "Identity");
    let users = rel_id(&s, "auth", "users");
    let identities = rel_id(&s, "auth", "identities");
    let field = |t, c, f: &str| field_ref(&s, t, c, f).and_then(|f| s.ids.field_id(f));
    let ids = &s.ids;
    let got = [
        ids.type_id(user).map(u64::from),
        ids.ctor_id(ctor_ref(&s, user, 0)).map(u64::from),
        ids.type_id(identity).map(u64::from),
        ids.ctor_id(ctor_ref(&s, identity, 0)).map(u64::from),
        ids.ctor_id(ctor_ref(&s, identity, 1)).map(u64::from),
        ids.relation_id(users).map(u64::from),
        ids.relation_id(identities).map(u64::from),
        field(user, Some(0), "id").map(u64::from),
        field(user, Some(0), "name").map(u64::from),
        field(identity, None, "id").map(u64::from),
        field(identity, None, "user").map(u64::from),
        field(identity, Some(0), "email").map(u64::from),
        field(identity, Some(1), "gid").map(u64::from),
        ids.key_id(users).map(u64::from),
        ids.key_id(identities).map(u64::from),
        ids.index_id(identities, 0).map(u64::from),
        ids.index_id(identities, 1).map(u64::from),
        ids.generated_id(users).map(u64::from),
        ids.generated_id(identities).map(u64::from),
        ids.set_id(identities, "OAuth").map(u64::from),
        ids.function_id(FnId(0)).map(u64::from),
    ];
    let want = [
        1024, 1025, 1026, 1027, 1028, 1029, 1030, 1024, 1025, 1026, 1027, 1028, 1030, 1024, 1025,
        1026, 1027, 1024, 1025, 1024, 1024,
    ];
    assert_eq!(want.map(Some), got);
}

/// Returns type `name` of engine module `module`.
fn engine_type(s: &Schema, module: &str, name: &str) -> TypeId {
    let m = s.module_named(module).expect("an engine module");
    s.module(m).types[name]
}

/// Returns the id of constructor `ctor` of type `ty` of engine module `module`.
fn fixed_ctor(s: &Schema, (module, ty, ctor): (&str, &str, &str)) -> Option<u64> {
    let def = engine_type(s, module, ty);
    let c = s.ty(def).ctor_named(ctor)?;
    s.ids.ctor_id(c).map(u64::from)
}

/// Returns the id of field `name` of constructor `ctor`, or of the header with `None`, of type
/// `ty` of engine module `module`.
fn fixed_field(
    s: &Schema,
    (module, ty, ctor, name): (&str, &str, Option<&str>, &str),
) -> Option<u64> {
    let def = engine_type(s, module, ty);
    let c = ctor.map(|c| s.ty(def).ctor_index(c).expect("a constructor"));
    field_ref(s, def, c, name)
        .and_then(|f| s.ids.field_id(f))
        .map(u64::from)
}

/// Assert that every type, constructor, field, relation, key and index of an engine module holds
/// an id under 1024.
fn each_engine_object_holds_an_id_under_1024(s: &Schema) {
    let ids = &s.ids;
    for (i, t) in s.types.iter().enumerate() {
        if !s.module(t.module).engine {
            continue;
        }
        let def = TypeId(i as u32);
        assert!(
            ids.type_id(def).is_some_and(|id| id.raw() < 1024),
            "`{}`",
            t.name
        );
        for c in t.ctor_refs() {
            let id = ids.ctor_id(c);
            assert!(
                id.is_some_and(|id| id.raw() < 1024),
                "a constructor of `{}`",
                t.name
            );
        }
        let declared = (t.header().iter().map(|f| (None, &f.name))).chain(
            t.ctors()
                .iter()
                .enumerate()
                .flat_map(|(k, c)| c.fields.iter().map(move |f| (Some(k as u32), &f.name))),
        );
        for (c, name) in declared {
            let id = field_ref(s, def, c, name).and_then(|f| ids.field_id(f));
            assert!(
                id.is_some_and(|id| id.raw() < 1024),
                "`{}` field `{name}`",
                t.name
            );
        }
    }
    for (i, r) in s.relations.iter().enumerate() {
        let rel = RelId(i as u32);
        assert!(
            ids.relation_id(rel).is_some_and(|id| id.raw() < 1024),
            "`{}`",
            r.name
        );
        assert!(
            ids.key_id(rel).is_some_and(|id| id.raw() < 1024),
            "`{}`",
            r.name
        );
        for k in 0..r.indexes.len() {
            let id = ids.index_id(rel, k);
            assert!(id.is_some_and(|id| id.raw() < 1024), "`{}` {k}", r.name);
        }
    }
}

#[test]
fn every_engine_object_holds_an_id_under_1024_and_the_pinned_ones_hold_theirs() {
    let s = build_src(&[]).unwrap();
    each_engine_object_holds_an_id_under_1024(&s);
    let ids = &s.ids;
    let ctors = [
        (("prelude", "Bool", "True"), 2),
        (("prelude", "RejectReason", "MigrationInProgress"), 372),
        (("prelude", "RejectReason", "KeyTooLarge"), 471),
        (("catalog", "ClauseBody", "Privilege"), 472),
        (("catalog", "ClauseBody", "Scope"), 476),
        (("catalog", "Decoy", "Decoy"), 483),
        (("catalog", "Request", "Request"), 489),
    ];
    for (ctor, want) in ctors {
        assert_eq!(Some(want), fixed_ctor(&s, ctor), "{ctor:?}");
    }
    let too_large = Some("KeyTooLarge");
    let fields = [
        (("prelude", "Option", Some("Some"), "value"), 0),
        (("prelude", "Result", Some("Ok"), "value"), 1),
        (("prelude", "Result", Some("Err"), "error"), 2),
        (("prelude", "RejectReason", Some("DumpDamaged"), "part"), 68),
        (("prelude", "RejectReason", Some("Internal"), "what"), 69),
        (
            ("prelude", "RejectReason", Some("RowTooLarge"), "relation"),
            70,
        ),
        (
            ("prelude", "RejectReason", Some("RowTooLarge"), "limit"),
            73,
        ),
        (("prelude", "Limit", Some("Rounds"), "rounds"), 563),
        (("prelude", "RejectReason", too_large, "relation"), 564),
        (("prelude", "RejectReason", too_large, "ctor"), 565),
        (("prelude", "RejectReason", too_large, "index"), 566),
        (("prelude", "RejectReason", too_large, "size"), 567),
        (("prelude", "RejectReason", too_large, "limit"), 568),
        (
            ("catalog", "ClauseBody", Some("Privilege"), "privilege"),
            569,
        ),
        (("catalog", "ClauseBody", Some("Privilege"), "target"), 570),
        (("catalog", "ClauseBody", Some("Scope"), "set"), 575),
        (("catalog", "Operator", Some("AddField"), "owner"), 581),
        (("catalog", "Decoy", Some("Decoy"), "key"), 582),
        (("catalog", "AuditEvent", Some("Login"), "listener"), 583),
        (("prelude", "Origin", Some("Migration"), "version"), 584),
        (("catalog", "AuditEvent", Some("Export"), "digest"), 585),
        (("catalog", "Request", Some("Request"), "reply"), 592),
        (("catalog", "AuditEvent", Some("Truncate"), "reached"), 593),
        (
            (
                "prelude",
                "RejectReason",
                Some("RequestCommitted"),
                "position",
            ),
            594,
        ),
    ];
    for (field, want) in fields {
        assert_eq!(Some(want), fixed_field(&s, field), "{field:?}");
    }
    let relation = |m, n| ids.relation_id(rel_id(&s, m, n)).map(u64::from);
    let key = |m, n| ids.key_id(rel_id(&s, m, n)).map(u64::from);
    let credentials = key("catalog", "credentials").expect("a key");
    let credentials_index = ids.index_id(rel_id(&s, "catalog", "credentials"), 0);
    let catalog_fields = ids
        .field_ids()
        .filter(|(f, _)| s.module(s.ty(f.def()).module).name != "prelude");
    let index_ids = ids
        .index_ids()
        .map(|(_, id)| id)
        .chain(ids.key_ids().map(|(_, id)| id));
    let got = [
        ids.type_id(engine_type(&s, "prelude", "Bool"))
            .map(u64::from),
        relation("catalog", "types"),
        relation("catalog", "audit"),
        relation("sys", "format"),
        key("catalog", "types"),
        key("catalog", "constructors"),
        credentials_index.map(|id| id.raw() - credentials),
        key("sys", "collations").map(|id| id - credentials),
        catalog_fields.map(|(_, id)| id.raw()).min(),
        ids.field_ids().map(|(_, id)| id.raw()).max(),
        index_ids.map(CatIndexId::raw).max(),
    ];
    assert_eq!([0, 219, 241, 340, 0, 1, 1, 2, 92, 595, 63].map(Some), got);
}

#[test]
fn a_constructor_ref_is_minted_only_for_a_constructor_the_type_has() {
    let s = build_src(&[RUNNING, "module mail\ntype Email = new Text"]).unwrap();
    let identity = s.ty(type_id(&s, "Identity"));
    let google = identity
        .ctor_named("Google")
        .expect("Identity declares Google");
    assert_eq!((type_id(&s, "Identity"), 1), (google.def(), google.index()));
    assert_eq!(Some(google), identity.ctor_at(1));
    assert_eq!(None, identity.ctor_named("Missing"));
    assert_eq!(None, identity.ctor_at(2));
    assert_eq!(
        vec![identity.ctor_named("EmailPass"), Some(google)],
        identity.ctor_refs().map(Some).collect::<Vec<_>>()
    );
    let email = s.ty(type_id(&s, "Email"));
    assert_eq!(None, email.ctor_named("Email"));
    let only = email.ctor_at(0).expect("a newtype's one constructor");
    assert_eq!((type_id(&s, "Email"), 0), (only.def(), only.index()));
    assert_eq!(None, email.ctor_at(1));
    assert_eq!(vec![only], email.ctor_refs().collect::<Vec<_>>());
}

#[test]
fn a_field_ref_places_a_header_field_in_the_header_whichever_constructor_names_it() {
    let s = build_src(&[RUNNING]).unwrap();
    let identity = s.ty(type_id(&s, "Identity"));
    let (email_pass, google) = (
        identity.ctor_named("EmailPass"),
        identity.ctor_named("Google"),
    );
    let place = |c, name: &str| identity.field(c, name).map(|f| (f.part(), f.pos()));
    assert_eq!(Some((FieldPart::Header, 1)), place(None, "user"));
    assert_eq!(Some((FieldPart::Header, 1)), place(google, "user"));
    assert_eq!(Some((FieldPart::Ctor(0), 1)), place(email_pass, "hash"));
    assert_eq!(Some((FieldPart::Ctor(1), 0)), place(google, "gid"));
    assert_eq!(None, place(google, "hash"));
    assert_eq!(None, place(None, "hash"));
    assert_eq!(None, place(email_pass, "missing"));
    let hash = identity.field(email_pass, "hash").unwrap();
    assert_eq!("hash", identity.field_def(hash).name);
    let names: Vec<_> = identity
        .field_refs()
        .map(|(f, d)| (f.ctor(), d.name.as_str()))
        .collect();
    let expected = [
        (None, "id"),
        (None, "user"),
        (Some(0), "email"),
        (Some(0), "hash"),
        (Some(1), "gid"),
    ];
    assert_eq!(expected.to_vec(), names);
}

#[test]
fn the_engine_constructors_name_their_declarations_and_the_schemas_own_principal() {
    let named = |s: &Schema, c: CtorRef| {
        let t = s.ty(c.def());
        (
            s.module(t.module).name.clone(),
            t.name.clone(),
            t.ctor_def(c).name.clone(),
        )
    };
    let own = |m: &str, t: &str, c: &str| (m.to_string(), t.to_string(), c.to_string());
    let s = build_src(&[]).unwrap();
    let e = s.engine_ctors();
    assert_eq!(own("prelude", "Bool", "False"), named(&s, e.bool_false()));
    assert_eq!(own("prelude", "Bool", "True"), named(&s, e.bool_true()));
    assert_eq!(
        own("prelude", "Principal", "Service"),
        named(&s, e.service())
    );
    assert_eq!(own("catalog", "Role", "Role"), named(&s, e.role()));
    assert_eq!(
        own("catalog", "RoleGrant", "RoleGrant"),
        named(&s, e.role_grant())
    );
    assert_eq!(
        own("catalog", "GrantKind", "Deployment"),
        named(&s, e.deployment())
    );
    assert_eq!(own("sys", "Finding", "Violation"), named(&s, e.violation()));
    let s = build_src(&[&module(
        "type Principal = Service { name: Text } | EndUser { u: Text } | Anonymous",
    )])
    .unwrap();
    let service = s.engine_ctors().service();
    assert_eq!(own("m", "Principal", "Service"), named(&s, service));
    assert_eq!(0, service.index());
}

/// Assert that the reverse lookup `of` finds exactly its object for each pair of `pairs`.
///
/// Returns how many pairs it checked.
fn finds_each<K: PartialEq + std::fmt::Debug, I: Copy + std::fmt::Display>(
    kind: &str,
    pairs: impl Iterator<Item = (K, I)>,
    of: impl Fn(I) -> Option<K>,
) -> usize {
    let mut seen = 0;
    for (k, id) in pairs {
        assert_eq!(Some(k), of(id), "{kind} {id}");
        seen += 1;
    }
    seen
}

#[test]
fn every_id_of_a_built_schema_finds_its_object() {
    let src = format!(
        "{RUNNING}aggregate longest (x: Text) -> Text =
  state {{ best: Text }}
  init {{ best: \"\" }}
  step (s, x) -> if scalar_len(x) > scalar_len(s.best) then {{ best: x }} else s
  merge (a, b) -> if scalar_len(b.best) > scalar_len(a.best) then b else a
  finish s -> s.best
constraint nameless = from u in users where u.name == \"\" select u
"
    );
    let s = build_src(&[&src]).unwrap();
    let ids = &s.ids;
    let seen = finds_each("type", ids.type_ids(), |id| ids.type_of(id))
        + finds_each("constructor", ids.ctor_ids(), |id| ids.ctor_of(id))
        + finds_each("relation", ids.relation_ids(), |id| ids.relation_of(id))
        + finds_each("field", ids.field_ids(), |id| ids.field_of(id))
        + finds_each(
            "set",
            ids.set_ids()
                .map(|SetId { rel: r, name, id }| ((r, name), id)),
            |id| ids.set_of(id),
        )
        + finds_each("index", ids.index_ids(), |id| ids.index_of(id))
        + finds_each("function", ids.function_ids(), |id| ids.function_of(id))
        + finds_each("aggregate", ids.aggregate_ids(), |id| ids.aggregate_of(id))
        + finds_each(
            "constraint",
            ids.constraint_ids()
                .map(|(c, id)| (DenialIdx::Constraint(c), id)),
            |id| ids.denial_of(id),
        )
        + finds_each(
            "check",
            ids.check_ids().map(|(c, id)| (DenialIdx::Check(c), id)),
            |id| ids.denial_of(id),
        );
    let rules = finds_each("rule", ids.rule_ids(), |id| ids.rule_of(id));
    let user = type_id(&s, "User");
    let users = rel_id(&s, "auth", "users");
    let identities = rel_id(&s, "auth", "identities");
    assert_eq!(Some(user), ids.type_of(CatTypeId::from_raw(1024)));
    assert_eq!(Some(users), ids.relation_of(CatRelId::from_raw(1029)));
    let oauth = ids.set_of(CatSetId::from_raw(1024));
    assert_eq!(Some((identities, "OAuth")), oauth);
    let unique = ids.index_of(CatIndexId::from_raw(1026));
    assert_eq!(Some((identities, 0)), unique);
    assert_eq!(
        Some(FnId(0)),
        ids.function_of(CatFunctionId::from_raw(1024))
    );
    assert_eq!(Some(0), ids.aggregate_of(CatFunctionId::from_raw(1025)));
    assert_eq!(
        s.constraint_defs()
            .find(|(_, c)| c.name == "nameless")
            .map(|(c, _)| DenialIdx::Constraint(c)),
        ids.denial_of(CatConstraintId::from_raw(1024 + rules as u64))
    );
    let first = ids.rule_of(CatConstraintId::from_raw(1024));
    assert_eq!(Some(Rule::Key(users)), first);
    assert!(seen > 1000, "{seen} ids");
}

fn relation(s: &Schema, name: &str) -> RelId {
    let m = s.module_named("m").unwrap();
    match s.module(m).values[name] {
        ValueDef::Relation(r) => r,
        other => panic!("`{name}` is a relation, found {other:?}"),
    }
}

#[test]
fn reference_fields_name_their_holders_targets_and_leading_indexes() {
    let s = build_src(&[&module(
        "type U = { id: Key us }
relation us : U key id generate sequence
type N { id: Key ns, owner: Key us }
  = A { parent: Option (Key ns), by: Key us }
  | B { tag: Text, other: Key us }
relation ns : N key id generate sequence
  index (by) in A
type M = { u: Key us, n: I64 }
relation ms : M key u",
    )])
    .unwrap();
    let (us, ns, ms) = (relation(&s, "us"), relation(&s, "ns"), relation(&s, "ms"));
    let got: Vec<_> = s
        .reference_fields(ns)
        .into_iter()
        .map(|f| {
            (
                f.ctor,
                f.field,
                f.at,
                f.ctors,
                s.declared(f.target),
                f.target_ctors,
                f.optional,
                f.index,
            )
        })
        .collect();
    assert_eq!(
        vec![
            (
                None,
                "owner".to_string(),
                1,
                vec![0, 1],
                us,
                None,
                false,
                ReferenceIndex::Implied
            ),
            (
                Some(0),
                "parent".to_string(),
                2,
                vec![0],
                ns,
                None,
                true,
                ReferenceIndex::Implied
            ),
            (
                Some(0),
                "by".to_string(),
                3,
                vec![0],
                us,
                None,
                false,
                ReferenceIndex::Declared(0)
            ),
            (
                Some(1),
                "other".to_string(),
                3,
                vec![1],
                us,
                None,
                false,
                ReferenceIndex::Implied
            ),
        ],
        got
    );
    assert_eq!(
        vec!["owner", "parent", "other"],
        s.implied_indexes(ns)
            .iter()
            .map(|i| i.field.as_str())
            .collect::<Vec<_>>()
    );
    let keyed = s.reference_fields(ms);
    assert_eq!(1, keyed.len());
    assert_eq!(
        ("u", ReferenceIndex::Key),
        (keyed[0].field.as_str(), keyed[0].index)
    );
    assert!(s.reference_fields(us).is_empty());
}

#[test]
fn a_key_reaches_the_types_of_its_relations_key_fields_at_their_arguments() {
    let s = build_src(&[&module(
        "type Tier = Free | Paid\ntype Mark = Ink\ntype P a = { k: a, n: Text, m: Mark }\nrelation ps : P Tier key (k, n)",
    )])
    .unwrap();
    let key = Ty::Key {
        rel: RelRef::Declared(rel_id(&s, "m", "ps")),
        ctors: KeyCtors::All,
    };
    assert!(s.reaches(&key, type_id(&s, "Tier")));
    assert!(!s.reaches(&key, type_id(&s, "Mark")));
}

fn ctor_ref(s: &Schema, def: TypeId, c: u32) -> CtorRef {
    s.ty(def).ctor_at(c).expect("a constructor")
}

/// Returns field `name` of constructor `c` of `def` of `s`, of the header for `None`.
fn field_ref(s: &Schema, def: TypeId, c: Option<u32>, name: &str) -> Option<FieldRef> {
    let td = s.ty(def);
    td.field(c.and_then(|c| td.ctor_at(c)), name)
        .filter(|f| f.ctor() == c)
}

#[test]
fn the_field_ids_of_a_type_run_header_first_then_each_constructor_by_position() {
    let s = build_src(&[&module(
        "type T { z: I64 } = A { y: I64, b: I64 } | B { a: I64 }\nrelation ts : T key z",
    )])
    .unwrap();
    let def = type_id(&s, "T");
    let td = s.ty(def);
    let names: Vec<&str> = s
        .ids
        .type_field_ids(def)
        .map(|(f, _)| td.field_def(f).name.as_str())
        .collect();
    assert_eq!(vec!["z", "y", "b", "a"], names);
}

fn is_ordered(s: &Schema, ty: &Ty) -> bool {
    s.is_ordered(ty)
        .expect("no key of the type names a later relation")
}

fn is_ordered_with(s: &Schema, ty: &Ty, param: &dyn Fn(u32) -> bool) -> bool {
    s.is_ordered_with(ty, param)
        .expect("no key of the type names a later relation")
}

#[test]
fn a_key_of_a_relation_a_later_operator_adds_has_the_form_of_the_empty_record() {
    let file = parse_schema(
        "module m\ntype O = { id: Key os, u: Key later }\nrelation os : O key id generate sequence",
        Options::default(),
    )
    .ok()
    .unwrap();
    let ahead = Ahead::new(
        "m".to_string(),
        "later".to_string(),
        false,
        AheadState::Pending,
        Adder::Operator(0),
    );
    let s = build_ahead(&[(FileId::FIRST, file)], &[ahead]).unwrap();
    let o = s.ty(s.relation(relation(&s, "os")).elem_def);
    let u = &o.field_named(0, "u").unwrap().ty;
    assert_eq!(
        crate::textual::Form::Record(crate::textual::Named::default()),
        crate::textual::Form::of(&s, u)
    );
}

#[test]
fn a_value_holds_a_key_of_a_relation_a_later_operator_adds_through_each_type_former() {
    let file = parse_schema(
        "module m
type O = { id: Key os, n: I64 }
relation os : O key id generate sequence
type R = { b: Key later, o: Option (Key later) }
type S = A { k: Key later } | B { n: I64 }
type P a = { k: Text, v: a }
type E = new Text
type K = { l: Key later, m: I64 }
relation ks : K key l
type N { id: Key nodes } = Lit { l: Key later } | Add { a: Key nodes }
relation nodes : N key id generate sequence
type H { id: Key hs } = H { l: Key later }
relation hs : H key id generate sequence
type Q a = { k: a }
relation qs : Q (Key later) key k",
        Options::default(),
    )
    .ok()
    .unwrap();
    let ahead = Ahead::new(
        "m".to_string(),
        "later".to_string(),
        false,
        AheadState::Pending,
        Adder::Operator(0),
    );
    let s = build_ahead(&[(FileId::FIRST, file)], &[ahead]).unwrap();
    let m = s.module_named("m").unwrap();
    let data = |name: &str, args: Vec<Ty>| Ty::Data {
        def: s.module(m).types[name],
        args,
        ctors: None,
    };
    let key = |name: &str| Ty::Key {
        rel: RelRef::Declared(relation(&s, name)),
        ctors: KeyCtors::All,
    };
    let r = s.ty(s.module(m).types["R"]);
    let later = r.field_named(0, "b").unwrap().ty.clone();
    let refused = Err("`later` is added by a later operator of this migration".to_string());
    for (case, ty, want) in [
        ("direct", later.clone(), refused.clone()),
        (
            "option",
            r.field_named(0, "o").unwrap().ty.clone(),
            refused.clone(),
        ),
        (
            "nested record",
            Ty::Record(Fields::new([(
                "a".to_string(),
                Ty::Record(Fields::new([("b".to_string(), later.clone())])),
            )])),
            refused.clone(),
        ),
        (
            "sum constructor field",
            data("S", Vec::new()),
            refused.clone(),
        ),
        ("type argument", data("P", vec![later]), refused.clone()),
        ("newtype base", data("E", Vec::new()), Ok(())),
        ("relation key field", key("ks"), refused.clone()),
        (
            "relation key field of a type argument",
            key("qs"),
            refused.clone(),
        ),
        ("recursive type", data("N", Vec::new()), refused),
        ("key of a row holding one", key("hs"), Ok(())),
        ("tag", Ty::Tag(Box::new(data("S", Vec::new()))), Ok(())),
        ("none", data("O", Vec::new()), Ok(())),
    ] {
        assert_eq!(want, s.holds_no_ahead_key(&ty), "{case}");
    }
}

#[test]
fn a_schema_missing_the_catalog_id_of_any_identified_object_is_not_committed() {
    let files = vec![(
        FileId::FIRST,
        parse_schema(RUNNING, Options::default()).ok().unwrap(),
    )];
    let full = build(&files).expect("the schema builds");
    let ids = full.ids();
    let slots: Vec<Slot> = ids
        .type_ids()
        .map(|(t, _)| Slot::Type(t))
        .chain(ids.ctor_ids().map(|(c, _)| Slot::Ctor(c)))
        .chain(ids.field_ids().map(|(f, _)| Slot::Field(f)))
        .chain(ids.relation_ids().map(|(r, _)| Slot::Relation(r)))
        .chain(ids.key_ids().map(|(r, _)| Slot::Key(r)))
        .chain(ids.index_ids().map(|((r, at), _)| Slot::Index(r, at)))
        .collect();
    let user = |s: &Slot| {
        let module = match s {
            Slot::Type(t) => full.ty(*t).module,
            Slot::Ctor(c) => full.ty(c.def()).module,
            Slot::Field(f) => full.ty(f.def()).module,
            Slot::Relation(r) | Slot::Key(r) | Slot::Index(r, _) => full.relation(*r).module,
            _ => unreachable!("only identified objects are drawn"),
        };
        full.module(module).name == "auth"
    };
    let kinds: std::collections::HashSet<_> = slots
        .iter()
        .filter(|s| user(s))
        .map(std::mem::discriminant)
        .collect();
    assert_eq!(6, kinds.len(), "the schema holds every identified kind");
    let committed: Vec<&Slot> = slots
        .iter()
        .filter(|slot| {
            let without = |built: &Schema| {
                let mut ids = built.ids().clone();
                ids.forget(slot);
                ids
            };
            let s =
                build_with(&files, &[], &without, &States::default()).expect("the schema builds");
            Committed::new(s).is_some()
        })
        .collect();
    assert_eq!(Vec::<&Slot>::new(), committed);
}

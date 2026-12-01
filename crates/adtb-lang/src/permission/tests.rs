use super::*;
use crate::ast::{BundleItem, ExampleItem};
use crate::check::{
    Adhoc, AsCommitted, Checker, Compiled, check_adhoc, check_query, check_schema, check_txn,
};
use crate::parse::{Options, parse_adhoc, parse_example, parse_schema, parse_type};
use crate::resolve::Visible;
use crate::schema::Committed;
use crate::span::FileId;

const SCHEMA: &str = r"
module app
type Row = { id: I64, public: Text, secret: Text }
relation left : Row key id
relation right : Row key id
type Flow { id: I64, secret: Text }
  = Draft { public: Text } | Sent { public: Text } | Void
relation flow : Flow key id
type Link = { id: I64, target: Key left }
relation links : Link key id
fn public_of (r: Row) -> Text = r.public
fn indirect (r: Row) -> Text = public_of(r)
fn apply (f: Row -> Text, r: Row) -> Text = f(r)
fn ignore (r: Row) -> I64 = 0
fn all () -> Set Row = left
relation rejects : RejectedRow key (load, line)
";

fn schema(extra: &str) -> Committed {
    let text = format!("{SCHEMA}\n{extra}");
    let file = parse_schema(&text, Options::default())
        .ok()
        .expect("schema parses");
    crate::schema::build(&[(FileId(0), file)]).expect("schema builds")
}

/// Returns the requirements of the first statement of checked ad hoc text `adhoc` as the engine
/// joins them: what it reads by inspection and what its normal form writes.
pub(crate) fn first_needs(
    c: &Compiled<impl AsCommitted>,
    adhoc: &Adhoc,
) -> Result<Requirements, Error> {
    let schema = adhoc.schema(c.committed());
    let normal = crate::norm::adhoc(c, adhoc).map_err(Error::Normalization)?;
    let params: Vec<Var> = normal.params().values().copied().collect();
    let text = c.of_adhoc(adhoc);
    let program = crate::norm::program(&text).map_err(Error::Normalization)?;
    let src = adhoc.sources()[0];
    let read = super::reads(schema, &crate::reads::of(&text, src)?);
    needs(
        schema,
        &program,
        normal.terms(),
        [normal.items()[0]],
        &params,
        read,
    )
}

fn requirements(s: &Committed, params: &[(&str, &str)], text: &str) -> Requirements {
    let program = check_schema(s).expect("schema checks");
    let checker = Checker::of_adhoc(s, Visible::all(s));
    let params = params
        .iter()
        .map(|(name, ty)| {
            let ty = parse_type(ty, Options::default())
                .ok()
                .expect("type parses");
            (
                name.to_string(),
                checker
                    .resolve_type(&ty, crate::schema::FnTypes::Allowed)
                    .expect("type checks"),
            )
        })
        .collect();
    let items = parse_adhoc(text, Options::default())
        .ok()
        .expect("text parses");
    let checked =
        check_adhoc(&program, &items, &params).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    first_needs(&program, &checked).expect("requirements analyze")
}

fn target(s: &Schema, name: &str, ctor: &str) -> Target {
    let r = RelId(
        s.relations
            .iter()
            .position(|r| r.name == name)
            .expect("relation") as u32,
    );
    let d = s.relation(r).elem_def;
    let c = s.ty(d).ctor_named(ctor).expect("constructor");
    Target {
        relation: s.ids().relation_id(r).unwrap(),
        constructor: s.ids().ctor_id(c).unwrap(),
    }
}

fn field(s: &Schema, relation: &str, ctor: &str, name: &str) -> CatFieldId {
    let r = s
        .relations
        .iter()
        .find(|r| r.name == relation)
        .expect("relation");
    let td = s.ty(r.elem_def);
    let f = td.field(td.ctor_named(ctor), name).expect("field");
    s.ids().field_id(f).unwrap()
}

fn reads(s: &Schema, relation: &str, ctor: &str, names: &[&str]) -> BTreeSet<Requirement> {
    let t = target(s, relation, ctor);
    std::iter::once(Requirement::ReadConstructor(t))
        .chain(
            std::iter::once("id")
                .chain(names.iter().copied())
                .map(|f| Requirement::ReadField(t, field(s, relation, ctor, f))),
        )
        .collect()
}

/// Assert that `got` asks exactly `want` beyond reading relations.
fn assert_writes(got: &Requirements, want: BTreeSet<Requirement>) {
    let written = got.iter().filter(|r| {
        !matches!(
            r,
            Requirement::ReadConstructor(_) | Requirement::ReadField(..)
        )
    });
    assert_eq!(written.cloned().collect::<BTreeSet<_>>(), want);
}

#[test]
fn unchanged_fields_carry_without_update() {
    let s = schema("");
    let mut want = BTreeSet::new();
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "public"),
    ));
    let text = "update x in left set Row { x with public: \"changed\" }";
    assert_writes(&requirements(&s, &[], text), want);
}

#[test]
fn identity_arms_require_only_true_retag_edges() {
    let s = schema("");
    let mut want = BTreeSet::new();
    want.insert(Requirement::Retag {
        relation: target(&s, "flow", "Draft").relation,
        from: target(&s, "flow", "Draft").constructor,
        to: target(&s, "flow", "Sent").constructor,
    });
    let text = "update x in flow set match x | Draft d -> Sent { public: \"sent\" } | Sent s -> s | Void v -> v";
    assert_writes(&requirements(&s, &[], text), want);
}

#[test]
fn delete_and_insert_remain_separate_rights() {
    let s = schema("");
    let mut want = BTreeSet::new();
    want.insert(Requirement::Delete(target(&s, "left", "Row")));
    assert_writes(&requirements(&s, &[], "delete x in left"), want);
    let got = requirements(
        &s,
        &[],
        "insert left { id: 1, public: \"p\", secret: \"s\" }",
    );
    assert_writes(
        &got,
        BTreeSet::from([Requirement::Insert(target(&s, "left", "Row"))]),
    );
}

#[test]
fn old_aliases_prove_identity_but_fresh_function_results_do_not() {
    let s =
        schema("fn copy (r: Row) -> Row = r\nfn fetch (k: Key left) -> Row = match k | Row r -> r");
    for text in [
        "update x in left set copy(x)",
        "update x in left set copy(copy(x))",
    ] {
        assert_writes(&requirements(&s, &[], text), BTreeSet::new());
    }
    let text = "update x in all() set fetch(key x)";
    let got = requirements(&s, &[], text);
    let mut want = BTreeSet::new();
    for name in ["public", "secret"] {
        want.insert(Requirement::UpdateField(
            target(&s, "left", "Row"),
            field(&s, "left", "Row", name),
        ));
    }
    assert_writes(&got, want);
}

#[test]
fn file_capability_is_separate_from_relation_grant_option() {
    let s = schema("");
    let got = requirements(
        &s,
        &[],
        r#"from x in read_csv("input.csv", Row) select x.public"#,
    );
    assert_writes(&got, BTreeSet::from([Requirement::ReadFiles]));
    let mut grants = EffectiveGrants::default();
    assert_eq!(
        got.missing(&grants, Mode::Registration),
        vec![Requirement::ReadFiles]
    );
    grants.read_files = true;
    assert!(got.missing(&grants, Mode::Registration).is_empty());
}

#[test]
fn upsert_implicit_lookup_writes_by_insert_only() {
    let s = schema("");
    let text =
        r#"insert left { id: 1, public: "p", secret: "s" } unless conflict on key else skip"#;
    assert_writes(
        &requirements(&s, &[], text),
        BTreeSet::from([Requirement::Insert(target(&s, "left", "Row"))]),
    );
}

#[test]
fn rejects_requires_its_destination_insert() {
    let s = schema("");
    let text =
        r#"insert left from (from x in read_csv("input.csv", Row) select x) rejects into rejects"#;
    let mut want = BTreeSet::from([
        Requirement::ReadFiles,
        Requirement::Insert(target(&s, "left", "Row")),
    ]);
    want.insert(Requirement::Insert(target(&s, "rejects", "RejectedRow")));
    assert_writes(&requirements(&s, &[], text), want);
}

#[test]
fn coverage_uses_explicit_snapshots_and_relation_grant_option() {
    let s = schema("");
    let got = requirements(&s, &[], "from x in left select x.secret");
    let grant = EffectiveGrant {
        right: Right::Read {
            target: target(&s, "left", "Row"),
            fields: BTreeSet::from([field(&s, "left", "Row", "secret")]),
        },
        grant_option: false,
    };
    let mut grants = EffectiveGrants {
        relations: vec![grant],
        read_files: false,
    };
    assert!(got.missing(&grants, Mode::Ordinary).is_empty());
    assert_eq!(
        got.missing(&grants, Mode::Registration),
        got.iter().cloned().collect::<Vec<_>>()
    );
    grants.relations[0].grant_option = true;
    assert!(got.missing(&grants, Mode::Registration).is_empty());
    grants.relations.clear();
    let missing = got.missing(&grants, Mode::Ordinary);
    assert_eq!(missing, got.iter().cloned().collect::<Vec<_>>());
    assert!(missing.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn key_reads_are_implicit_in_even_an_empty_read_field_grant() {
    let s = schema("");
    let got = requirements(&s, &[], "count(x for x in left)");
    let grants = EffectiveGrants {
        relations: vec![EffectiveGrant {
            right: Right::Read {
                target: target(&s, "left", "Row"),
                fields: BTreeSet::new(),
            },
            grant_option: true,
        }],
        read_files: false,
    };
    assert!(got.missing(&grants, Mode::Registration).is_empty());
}

#[test]
fn keyless_relations_require_no_physical_identity_field() {
    let text = "module app\ntype Plain = { public: Text }\nrelation plain : Plain";
    let parsed = parse_schema(text, Options::default()).ok().expect("parses");
    let errors = crate::schema::build(&[(FileId(0), parsed)])
        .expect_err("keyless relations are not checked input");
    assert!(
        errors
            .iter()
            .any(|e| e.diag.message == "a relation declares exactly one key")
    );
}

#[test]
fn renames_preserve_stable_requirement_identities() {
    use crate::evolve::{Source, SourceDecl};
    let source = Source::new(vec![
        SourceDecl {
            module: "app".to_string(),
            text: "type Item = Entry { id: I64, secret: Text }".to_string(),
        },
        SourceDecl {
            module: "app".to_string(),
            text: "relation items : Item key id".to_string(),
        },
    ])
    .expect("source builds");
    let before = requirements(
        &Committed::new(source.schema().expect("schema")).expect("an applied migration settles"),
        &[],
        "from x in items select x.secret",
    );
    let text = "module app\nrename field Item.Entry.secret to hidden\nrename constructor Item.Entry to Renamed\nrename relation items to renamed\nrename type Item to Thing";
    let migration = crate::parse::parse_migration(text, Options::default())
        .ok()
        .expect("migration parses");
    let source = source.migrate(&migration, text).expect("renames apply");
    let after = requirements(
        &Committed::new(source.schema().expect("schema")).expect("an applied migration settles"),
        &[],
        "from x in renamed select x.hidden",
    );
    assert_eq!(before, after);
}

#[test]
fn fix_identity_updates_keep_their_actual_old_copy_evidence() {
    let s = schema("");
    let text = "update x in (fix rows = left union rows in rows) set x";
    assert_writes(&requirements(&s, &[], text), BTreeSet::new());
}

#[test]
fn retag_edges_do_not_form_a_source_destination_cross_product() {
    let s = schema("");
    let text = r#"update x in flow set match x | Draft d -> Sent { public: "s" } | Sent s -> Void {} | Void v -> v"#;
    let mut want = BTreeSet::new();
    for (from, to) in [("Draft", "Sent"), ("Sent", "Void")] {
        want.insert(Requirement::Retag {
            relation: target(&s, "flow", from).relation,
            from: target(&s, "flow", from).constructor,
            to: target(&s, "flow", to).constructor,
        });
    }
    assert_writes(&requirements(&s, &[], text), want);
}

#[test]
fn implicit_cascade_actions_add_no_user_rights() {
    let s = schema(
        "type Child = { id: I64, parent: Key left on delete cascade }\nrelation children : Child key id",
    );
    let mut want = BTreeSet::new();
    want.insert(Requirement::Delete(target(&s, "left", "Row")));
    assert_writes(&requirements(&s, &[], "delete x in left"), want);
}

#[test]
fn coverage_separates_updates_inserts_deletes_and_retags() {
    let s = schema("");
    let t = target(&s, "left", "Row");
    let read = EffectiveGrant {
        right: Right::Read {
            target: t,
            fields: BTreeSet::new(),
        },
        grant_option: true,
    };
    let mut grants = EffectiveGrants {
        relations: vec![read],
        read_files: false,
    };
    let updated = requirements(
        &s,
        &[],
        r#"update x in left set Row { x with public: "p" }"#,
    );
    let field = field(&s, "left", "Row", "public");
    assert_eq!(
        updated.missing(&grants, Mode::Ordinary),
        vec![Requirement::UpdateField(t, field)]
    );
    grants.relations.push(EffectiveGrant {
        right: Right::Update {
            target: t,
            fields: BTreeSet::from([field]),
        },
        grant_option: false,
    });
    assert!(updated.missing(&grants, Mode::Ordinary).is_empty());
    assert_eq!(
        updated.missing(&grants, Mode::Registration),
        vec![Requirement::UpdateField(t, field)]
    );
    let deleted = requirements(&s, &[], "delete x in left");
    assert_eq!(
        deleted.missing(&grants, Mode::Ordinary),
        vec![Requirement::Delete(t)]
    );
    grants.relations.push(EffectiveGrant {
        right: Right::Delete(t),
        grant_option: true,
    });
    assert!(deleted.missing(&grants, Mode::Registration).is_empty());
    let inserted = requirements(&s, &[], r#"insert left {id: 1, public: "p", secret: "s"}"#);
    assert_eq!(
        inserted.missing(&grants, Mode::Ordinary),
        vec![Requirement::Insert(t)]
    );
    grants.relations.push(EffectiveGrant {
        right: Right::Insert(t),
        grant_option: true,
    });
    assert!(inserted.missing(&grants, Mode::Registration).is_empty());
}

#[test]
fn coverage_requires_retag_even_with_insert_and_delete() {
    let s = schema("");
    let draft = target(&s, "flow", "Draft");
    let sent = target(&s, "flow", "Sent");
    let got = requirements(
        &s,
        &[],
        r#"update x in flow.Draft set Sent { public: "s" }"#,
    );
    let mut grants = EffectiveGrants {
        relations: vec![
            EffectiveGrant {
                right: Right::Read {
                    target: draft,
                    fields: BTreeSet::new(),
                },
                grant_option: true,
            },
            EffectiveGrant {
                right: Right::Delete(draft),
                grant_option: true,
            },
            EffectiveGrant {
                right: Right::Insert(sent),
                grant_option: true,
            },
        ],
        read_files: false,
    };
    let missing = Requirement::Retag {
        relation: draft.relation,
        from: draft.constructor,
        to: sent.constructor,
    };
    assert_eq!(got.missing(&grants, Mode::Ordinary), vec![missing]);
    grants.relations.push(EffectiveGrant {
        right: Right::Retag {
            relation: draft.relation,
            from: draft.constructor,
            to: sent.constructor,
        },
        grant_option: true,
    });
    assert!(got.missing(&grants, Mode::Registration).is_empty());
}

#[test]
fn partial_constructor_grants_report_every_missing_constructor_field() {
    let s = schema("");
    let got = requirements(&s, &[], "from x in flow.(Draft | Sent) select x.public");
    let grants = EffectiveGrants {
        relations: vec![EffectiveGrant {
            right: Right::Read {
                target: target(&s, "flow", "Draft"),
                fields: BTreeSet::from([field(&s, "flow", "Draft", "public")]),
            },
            grant_option: true,
        }],
        read_files: false,
    };
    assert_eq!(
        got.missing(&grants, Mode::Registration),
        reads(&s, "flow", "Sent", &["public"])
            .into_iter()
            .collect::<Vec<_>>()
    );
}

fn registered(s: &Committed, text: &str) -> Requirements {
    let program = check_schema(s).expect("schema checks");
    let module = s.module_named("app").expect("module app");
    let items = parse_example(text, Options::default())
        .ok()
        .expect("declaration parses");
    match items.into_iter().next() {
        Some(ExampleItem::BundleItem(BundleItem::Query(q))) => {
            let q = check_query(&program, module, &q).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            let normal = crate::norm::query(&program, &q).expect("the query normalises");
            checked(&program, q.source(), &normal)
        }
        Some(ExampleItem::BundleItem(BundleItem::Txn(t))) => {
            let t = check_txn(&program, module, &t).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            let normal = crate::norm::txn(&program, &t).expect("the transaction normalises");
            checked(&program, t.source(), &normal)
        }
        _ => panic!("{text}\nis not a query or transaction"),
    }
}

/// Returns what `src`, checked against `program` with normal form `normal`, reads and writes.
fn checked(
    program: &Compiled<&Committed>,
    src: crate::check::Source<'_>,
    normal: &crate::norm::NormalQuery,
) -> Requirements {
    let read = crate::reads::of(program, src).expect("the read set is within its limit");
    let mut out = super::reads(program.committed(), &read);
    let normal_program = crate::norm::program(program).expect("the program normalises");
    out.union(
        writes(
            program.committed(),
            &normal_program,
            normal.terms(),
            normal.body(),
            normal.params(),
        )
        .expect("requirements analyze"),
    );
    out
}

#[test]
fn registered_transactions_update_only_the_fields_they_set() {
    let s = schema("");
    let mut want = BTreeSet::new();
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "public"),
    ));
    let text = r#"txn t (k: I64) -> I64 =
  transact
    update x in left where x.id == k set Row { x with public: "p" }
    return k"#;
    assert_writes(&registered(&s, text), want.clone());
    let text = r#"txn t (k: I64) -> Set Text =
  transact
    let rows = update x in left where x.id == k set Row { x with public: "p" }
    return from x in rows select x.secret"#;
    assert_writes(&registered(&s, text), want);
}

#[test]
fn upsert_old_matches_charge_only_their_own_retag_edges() {
    let s = schema("");
    let text = r#"insert flow.Draft { id: 1, secret: "s", public: "p" } unless conflict on key else match old | Draft d -> update d set Sent { d with public: "q" } | Sent s -> fail "sent" | Void v -> skip"#;
    let draft = target(&s, "flow", "Draft");
    let want = BTreeSet::from([
        Requirement::Insert(draft),
        Requirement::Retag {
            relation: draft.relation,
            from: draft.constructor,
            to: target(&s, "flow", "Sent").constructor,
        },
    ]);
    assert_writes(&requirements(&s, &[], text), want);
}

const PARTIAL_ALIAS: &str = "transact
  let rows = from y in left where y.id + 1 > 0 select y
  update x in rows set ";

#[test]
fn an_update_through_an_alias_charges_a_field_taken_from_another_row() {
    let s = schema("");
    let text = format!(
        "{PARTIAL_ALIAS}Row {{ x with secret: match max(y.secret for y in rows) | Some m -> m.value | None -> x.secret }}"
    );
    let mut want = BTreeSet::new();
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "secret"),
    ));
    assert_writes(&requirements(&s, &[], &text), want);
}

#[test]
fn an_update_charges_a_field_taken_from_another_row_through_a_fix() {
    let s = schema("");
    let text = format!(
        "{PARTIAL_ALIAS}Row {{ x with secret: match max(y.secret for y in (fix r = rows union r in r)) | Some m -> m.value | None -> x.secret }}"
    );
    let mut want = BTreeSet::new();
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "secret"),
    ));
    assert_writes(&requirements(&s, &[], &text), want);
}

#[test]
fn an_upsert_update_of_old_charges_a_field_taken_from_another_row() {
    let s = schema("");
    let text = r#"insert left { id: 1, public: "p", secret: "s" } unless conflict on key else update old set Row { old with secret: match max(y.secret for y in left) | Some m -> m.value | None -> old.secret }"#;
    let mut want = BTreeSet::new();
    want.insert(Requirement::Insert(target(&s, "left", "Row")));
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "secret"),
    ));
    assert_writes(&requirements(&s, &[], text), want);
}

#[test]
fn an_update_through_an_alias_carries_its_own_row_unchanged() {
    let s = schema("");
    let text = format!(r#"{PARTIAL_ALIAS}Row {{ x with public: "p" }}"#);
    let mut want = BTreeSet::new();
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "public"),
    ));
    assert_writes(&requirements(&s, &[], &text), want);
}

#[test]
fn a_long_sequence_of_updates_that_may_match_nothing_analyzes() {
    let s = schema("");
    let updates: Vec<String> = (0..30)
        .map(|i| format!("update x in left where x.id == {i} set Row {{ x with public: \"p\" }}"))
        .collect();
    let text = format!("({})", updates.join(", "));
    let got = requirements(&s, &[], &text);
    let mut want = BTreeSet::new();
    want.insert(Requirement::UpdateField(
        target(&s, "left", "Row"),
        field(&s, "left", "Row", "public"),
    ));
    assert_writes(&got, want);
}

#[test]
fn rejects_requires_insert_on_its_one_constructor() {
    let s = schema("");
    let text = "insert right from (from x in left select x) rejects into rejects";
    let mut want = BTreeSet::new();
    want.insert(Requirement::Insert(target(&s, "right", "Row")));
    want.insert(Requirement::Insert(target(&s, "rejects", "RejectedRow")));
    assert_writes(&requirements(&s, &[], text), want);
}

#[test]
fn insert_without_rejects_requires_no_destination_insert() {
    let s = schema("");
    let text = "insert right from (from x in left select x)";
    let mut want = BTreeSet::new();
    want.insert(Requirement::Insert(target(&s, "right", "Row")));
    assert_writes(&requirements(&s, &[], text), want);
}

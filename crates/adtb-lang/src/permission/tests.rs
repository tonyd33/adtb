use super::*;
use crate::check::{Adhoc, AsCommitted, Checker, Compiled, check_adhoc, check_schema};
use crate::parse::{Options, parse_adhoc, parse_schema, parse_type};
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
    crate::schema::build(&[(FileId::FIRST, file)]).expect("schema builds")
}

/// Returns the requirements of the first statement of checked ad hoc text `adhoc` as the engine
/// joins them: what it reads by inspection and what its normal form writes.
pub(crate) fn first_needs(
    c: &Compiled<impl AsCommitted>,
    adhoc: &Adhoc,
) -> Result<Requirements, Error> {
    let schema = adhoc.schema(c.committed());
    let normal = crate::norm::adhoc(c, adhoc).expect("the text normalises");
    let text = c.of_adhoc(adhoc);
    let src = adhoc.sources()[0];
    let read = crate::reads::of(&text, src).expect("the read set is within its limit");
    let read = super::reads(schema, &read);
    needs(schema, normal.terms(), [normal.items()[0]], [read])
}

fn requirements(s: &Committed, params: &[(&str, &str)], text: &str) -> Requirements {
    admitted(s, params, text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// Returns the requirements of `text` as [`requirements`] does, or why the schema or the text
/// is refused.
fn admitted(s: &Committed, params: &[(&str, &str)], text: &str) -> Result<Requirements, String> {
    let program = check_schema(s).map_err(|e| format!("{e:?}"))?;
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
    let checked = check_adhoc(&program, &items, &params).map_err(|e| format!("{e:?}"))?;
    Ok(first_needs(&program, &checked).expect("requirements analyze"))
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
    let errors = crate::schema::build(&[(FileId::FIRST, parsed)])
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

/// Returns functions `pick0` to `pick{depth}`, each but the first a branch around a call of the
/// one before, all ending in the `public` field of their row.
fn picks(depth: usize) -> String {
    let mut out = String::from("fn pick0 (r: Row) -> Text = r.public\n");
    for i in 1..=depth {
        let before = i - 1;
        out.push_str(&format!(
            "fn pick{i} (r: Row) -> Text = if r.secret == \"{i}\" then r.public else pick{before}(r)\n"
        ));
    }
    out
}

/// Returns the update of `left` setting `public` to `pick{depth}` of the old row and `secret` to
/// a constant.
fn picked(depth: usize) -> String {
    format!(r#"update x in left set Row {{ x with public: pick{depth}(x), secret: "s" }}"#)
}

#[test]
fn an_update_copying_a_field_through_the_deepest_branches_admitted_is_charged_only_for_the_rest() {
    let admits = |depth: usize| admitted(&schema(&picks(depth)), &[], &picked(depth)).is_ok();
    let depth = (1..)
        .take_while(|&depth| admits(depth))
        .last()
        .expect("one branch is admitted");
    assert!(depth >= 32, "the chain is admitted only {depth} deep");
    let s = schema(&picks(depth));
    let t = target(&s, "left", "Row");
    assert_writes(
        &requirements(&s, &[], &picked(depth)),
        BTreeSet::from([Requirement::UpdateField(
            t,
            field(&s, "left", "Row", "secret"),
        )]),
    );
}

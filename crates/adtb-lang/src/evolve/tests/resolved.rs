use super::*;
use crate::parse::parse_migration;

const FIRST: &str = r#"module auth
add module auth
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity
  key id generate uuidv7
  unique (email) in EmailPass
add set OAuth of identities = Google | Apple
add unique (gid) in identities.Google
add index (user) in identities
add interval index (span(name, name)) in users
define fn display_name (i: Identity) -> Text = match i
  | EmailPass e -> e.email
  | Google g    -> g.gid
  | Apple a     -> a.sub
define fn stamp (t: Text) -> Text = host "stamp" version "1.2"
define aggregate longest (x: Text) -> Text =
  state { best: Text }
  init { best: "" }
  step (s, x) -> if scalar_len(x) > scalar_len(s.best) then { best: x } else s
  merge (a, b) -> if scalar_len(b.best) > scalar_len(a.best) then b else a
  finish s -> s.best
add constraint nameless = from u in users where u.name == "" select u
add check short_gid on identities.Google (scalar_len(gid) <= 64)
"#;

fn migrated(from: &Source, text: &str) -> Source {
    let file = parse_migration(text, Options::default())
        .ok()
        .expect("the migration parses");
    from.migrate(&file, text)
        .unwrap_or_else(|r| panic!("the migration applies: {r:?}"))
}

fn first() -> Source {
    migrated(&Source::default(), FIRST)
}

fn ops(src: &Source, number: u64) -> Vec<ResolvedOp> {
    src.resolved(number)
        .unwrap_or_else(|ds| panic!("migration {number} resolves: {ds:?}"))
}

#[test]
fn an_install_holds_its_package_and_an_uninstall_its_module() {
    let mut src = first();
    src.packages.insert(
        "geo-1.2.adtx".into(),
        "type Cell = { lat: F64, lon: F64 }".into(),
    );
    let src = migrated(
        &src,
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"\n",
    );
    assert_eq!(
        Resolved::Install {
            module: "geo".into(),
            version: "1.2".into(),
            package: "type Cell = { lat: F64, lon: F64 }".into(),
        },
        ops(&src, 2)[0].op
    );
    let src = migrated(&src, "module auth\nuninstall geo\n");
    assert_eq!(
        Resolved::Uninstall {
            module: "geo".into()
        },
        ops(&src, 3)[0].op
    );
}

#[test]
fn an_adopted_release_holds_its_data() {
    let mut src = first();
    src.packages.insert("tz-2026b.tzif".into(), "zones".into());
    let src = migrated(
        &src,
        "module auth\nadopt tzdb \"2026b\" from \"tz-2026b.tzif\"\n",
    );
    assert_eq!(
        Resolved::AdoptTzdb {
            release: "2026b".into(),
            data: "zones".into(),
        },
        ops(&src, 2)[0].op
    );
}

#[test]
fn an_adopted_release_whose_data_is_missing_is_refused_at_its_span() {
    let text = "module auth\nadopt tzdb \"2026b\" from \"tz-2026b.tzif\"\n";
    let src = migrated(&first(), text);
    let Err(Failed::Refused(ds)) = src.resolved(2) else {
        panic!("the release data is missing");
    };
    assert_eq!(1, ds.len(), "{ds:?}");
    assert_eq!(
        "the release data `tz-2026b.tzif` is not available",
        ds[0].message
    );
    assert_eq!(
        "adopt tzdb \"2026b\" from \"tz-2026b.tzif\"",
        &text[ds[0].span.range()]
    );
}

#[test]
fn a_script_holds_its_write_in_canonical_form() {
    let text = "module auth\nscript\n  update u in users where u.name == \"\" set { u with name: \"anon\" }\n";
    let src = migrated(&first(), text);
    assert_eq!(
        Resolved::Script {
            write: "update u in auth::users where u . name == \"\" set { u with name : \"anon\" }"
                .into(),
        },
        ops(&src, 2)[0].op
    );
}

#[test]
fn resolving_a_migration_the_log_lacks_is_refused() {
    assert_eq!(
        Err(Failed::Refused(vec![Diag::new(
            Span::default(),
            "migration 3 is not in the log"
        )])),
        first().resolved(3)
    );
}

#[test]
fn a_function_body_canonical_form_ignores_whitespace_and_comments() {
    let respaced = FIRST.replace(
        "define fn display_name (i: Identity) -> Text = match i\n  | EmailPass e -> e.email",
        "define fn display_name (i: Identity) -> Text =\n  -- by kind\n  match i | EmailPass   e ->  e.email",
    );
    assert_ne!(FIRST, respaced);
    let canonical = |src: &Source| {
        src.functions()
            .expect("the functions resolve")
            .into_iter()
            .find(|f| f.name == "display_name")
            .map(|f| match f.code {
                Code::Language { canonical, .. } => canonical,
                other => panic!("{other:?}"),
            })
    };
    assert_eq!(
        canonical(&first()),
        canonical(&migrated(&Source::default(), &respaced))
    );
}

/// Each place a declaration writes a type, as the operators that write `$T` there and their
/// canonical texts, which write the type as `$C`.
const TYPE_POSITIONS: &[(&[&str], &[&str])] = &[
    (&["add type V = { v: $T }"], &["type m::V = { v : $C }"]),
    (
        &["add type V { v: Option ($T) } = P { p: $T } | Q"],
        &["type m::V { v : Option ( $C ) } = m::P { p : $C } | m::Q"],
    ),
    (
        &["add type Q a = { k: a }", "add relation qs : Q ($T) key k"],
        &[
            "type m::Q a = { k : a }",
            "relation m::qs : m::Q ( $C ) key k",
        ],
    ),
    (
        &["define fn f (k: $T) -> Text = \"a\""],
        &["fn m::f ( k : $C ) -> Text = \"a\""],
    ),
    (
        &["define fn f (n: I64) -> Option ($T) = None"],
        &["fn m::f ( n : I64 ) -> Option ( $C ) = None"],
    ),
    (
        &["define fn f (n: I64) -> Text = ap(fn (k: Option ($T)) -> \"a\")"],
        &["fn m::f ( n : I64 ) -> Text = m::ap ( fn ( k : Option ( $C ) ) -> \"a\" )"],
    ),
    (
        &[
            "add constraint c = from w in ws where ap(fn (k: Option ($T)) -> \"a\") == \"b\" select w",
        ],
        &[
            "constraint m::c = from w in m::ws where m::ap ( fn ( k : Option ( $C ) ) -> \"a\" ) == \"b\" select w",
        ],
    ),
    (
        &["add check c on ws (ap(fn (k: Option ($T)) -> \"a\") == \"a\")"],
        &["check m::c on m::ws ( m::ap ( fn ( k : Option ( $C ) ) -> \"a\" ) == \"a\" )"],
    ),
    (
        &["add computed ws.q: Option ($T) = None"],
        &["q : Option ( $C ) = None"],
    ),
    (
        &["add computed ws.q: Text = ap(fn (k: Option ($T)) -> \"a\")"],
        &["q : Text = m::ap ( fn ( k : Option ( $C ) ) -> \"a\" )"],
    ),
    (
        &[
            "define aggregate g (x: Option ($T)) -> I64 = state { c: I64 } init { c: 0 } \
           step (s, x) -> s merge (a, b) -> a finish s -> s.c",
        ],
        &[
            "aggregate m::g ( x : Option ( $C ) ) -> I64 = state { c : I64 } init { c : 0 } \
           step ( s , x ) -> s merge ( a , b ) -> a finish s -> s . c",
        ],
    ),
    (
        &[
            "define aggregate g (x: I64) -> Option ($T) = state { c: I64 } init { c: 0 } \
           step (s, x) -> s merge (a, b) -> a finish s -> None",
        ],
        &[
            "aggregate m::g ( x : I64 ) -> Option ( $C ) = state { c : I64 } init { c : 0 } \
           step ( s , x ) -> s merge ( a , b ) -> a finish s -> None",
        ],
    ),
    (
        &[
            "define aggregate g (x: I64) -> I64 = state { c: Option ($T) } init { c: None } \
           step (s, x) -> s merge (a, b) -> a finish s -> 0",
        ],
        &[
            "aggregate m::g ( x : I64 ) -> I64 = state { c : Option ( $C ) } init { c : None } \
           step ( s , x ) -> s merge ( a , b ) -> a finish s -> 0",
        ],
    ),
    (
        &[
            "define aggregate g (x: I64) -> I64 = state { c: I64 } init { c: 0 } \
           step (s, x) -> if ap(fn (k: Option ($T)) -> \"a\") == \"a\" then s else s \
           merge (a, b) -> a finish s -> s.c",
        ],
        &[
            "aggregate m::g ( x : I64 ) -> I64 = state { c : I64 } init { c : 0 } \
           step ( s , x ) -> if m::ap ( fn ( k : Option ( $C ) ) -> \"a\" ) == \"a\" then s else s \
           merge ( a , b ) -> a finish s -> s . c",
        ],
    ),
    (
        &["add default ws.n = if ap(fn (k: Option ($T)) -> \"a\") == \"a\" then 1 else 2"],
        &["if m::ap ( fn ( k : Option ( $C ) ) -> \"a\" ) == \"a\" then 1 else 2"],
    ),
    (
        &[
            "define fn v () -> Set W = from w in ws where ap(fn (k: Option ($T)) -> \"a\") == \"a\" select w",
            "store v key id",
        ],
        &[
            "fn m::v ( ) -> Set m::W = from w in m::ws where m::ap ( fn ( k : Option ( $C ) ) -> \"a\" ) == \"a\" select w",
            "store m::v key id",
        ],
    ),
    (
        &["add field W.p: Option ($T) on delete clear fill None"],
        &["p : Option ( $C ) on delete clear"],
    ),
    (
        &["add constructor W.C { c: Option ($T) }"],
        &["m::C { c : Option ( $C ) }"],
    ),
];

/// Returns the text an operator copies into the schema, empty for one that copies none.
fn copied_text(op: &Resolved) -> &str {
    match op {
        Resolved::AddType { decl, .. }
        | Resolved::AddRelation { decl, .. }
        | Resolved::Body(
            ResolvedBody::DefineFn { decl, .. }
            | ResolvedBody::DefineAggregate { decl, .. }
            | ResolvedBody::Store { decl, .. },
        )
        | Resolved::Field(
            ResolvedField::AddComputed { decl, .. } | ResolvedField::Add { decl, .. },
        )
        | Resolved::Ctor(ResolvedCtor::Add { decl, .. }) => decl,
        Resolved::Body(
            ResolvedBody::AddConstraint { body, .. } | ResolvedBody::AddCheck { body, .. },
        ) => body,
        Resolved::Field(ResolvedField::AddDefault { value, .. }) => value,
        _ => "",
    }
}

#[test]
fn a_type_naming_what_the_migration_adds_later_is_stored_qualified_in_every_position() {
    let kinds = [
        ("Key zs", "Key m::zs"),
        ("Key ws.Settled", "Key m::ws . m::Settled"),
    ];
    let mut ran = 0;
    let mut differing = Vec::new();
    for (written, canonical) in kinds {
        for (operators, texts) in TYPE_POSITIONS {
            let operators: Vec<String> =
                operators.iter().map(|o| o.replace("$T", written)).collect();
            let text = format!(
                "module m\nadd module m\nadd type W {{ id: Key ws, n: I64 }} = A | B\n\
                 add relation ws : W key id generate sequence\n\
                 define fn ap [a] (g: Option a -> Text) -> Text = g(None)\n{}\n\
                 add type Z = {{ id: Key zs }}\nadd relation zs : Z key id generate sequence\nadd set Settled of ws = B\n",
                operators.join("\n")
            );
            let stored = std::panic::catch_unwind(|| {
                let file = parse_migration(&text, Options::default())
                    .ok()
                    .map_err(|e| format!("{e:?}"))?;
                let src = Source::default()
                    .migrate(&file, &text)
                    .map_err(|f| match f {
                        Failed::Refused(r) => {
                            let refused: Vec<&str> =
                                r.operators.iter().map(|d| d.message.as_str()).collect();
                            format!("{refused:?}")
                        }
                        Failed::Broken(d) => format!("the model fails: {}", d.message),
                    })?;
                let ops = src.resolved(1).map_err(|e| format!("{e:?}"))?;
                Ok::<_, String>(
                    ops[4..4 + operators.len()]
                        .iter()
                        .map(|o| copied_text(&o.op).to_string())
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_else(|p| {
                Err(p
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_else(|| "a panic".into()))
            });
            let expected: Vec<String> = texts.iter().map(|t| t.replace("$C", canonical)).collect();
            if Ok(&expected) != stored.as_ref() {
                differing.push(format!(
                    "{operators:?}\n  expected {expected:?}\n  stored   {stored:?}"
                ));
            }
            ran += 1;
        }
    }
    assert_eq!(2 * TYPE_POSITIONS.len(), ran);
    assert!(differing.is_empty(), "{}", differing.join("\n"));
}

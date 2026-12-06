use super::*;
use crate::ids as ids_key;
use crate::parse::parse_migration;
use crate::schema::{Committed, CtorRef, FieldRef};

#[path = "evolve_grant_tests.rs"]
mod grants;

#[path = "evolve_ids_tests.rs"]
mod ids;

#[path = "evolve_revert_tests.rs"]
mod revert;

#[path = "evolve_law_tests.rs"]
mod laws;

const RUNNING: &str = r"
module auth
type User = { id: Key users, name: Text }
type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
  | Apple     { sub: Text }
relation users : User key id generate sequence
relation identities : Identity
  key id generate uuidv7
  unique (email) in EmailPass
  unique (gid) in Google
  unique (sub) in Apple
set OAuth of identities = Google | Apple
fn display_name (i: Identity) -> Text = match i
  | EmailPass e -> e.email
  | Google g    -> g.gid
  | Apple a     -> a.sub
constraint login_present =
  from i in identities
  where match i
    | EmailPass e -> scalar_len(e.email) == 0
    | Google g    -> scalar_len(g.gid) == 0
    | Apple a     -> scalar_len(a.sub) == 0
  select i
";

/// The names of a write state's objects: the module, the relation variable or type, and the
/// constructor.
type StateNames = (String, String, String);

/// Returns the write states of `src` by the names of their objects: of constructor relations,
/// then of value-level constructors, a constructor of the source's or the engine's.
fn named_states(src: &Source) -> (BTreeMap<StateNames, State>, BTreeMap<StateNames, State>) {
    let key = |id: u64, kind: ids_key::KeyKind| {
        src.ids
            .iter()
            .find(|(k, x)| **x == id && k.kind() == kind)
            .map(|(k, _)| k.clone())
    };
    let held = |id: u64, kind: ids_key::KeyKind| {
        key(id, kind).expect("a write state names objects the source holds")
    };
    let named = |k: &ObjectKey| k.name().expect("a named object").to_string();
    let module = |k: &ObjectKey| match k.owner() {
        ids_key::Owner::Module(m) => m.clone(),
        ids_key::Owner::Object(..) => panic!("a module's object"),
    };
    let ctor = |c: CatCtorId| -> StateNames {
        let Some(k) = key(c.raw(), ids_key::KeyKind::Ctor) else {
            return ids_key::TYPES
                .iter()
                .find_map(|&(m, t, _, ctors)| {
                    let (name, _) = ctors.iter().find(|&&(_, id)| id == c.raw())?;
                    Some((m.to_string(), t.to_string(), (*name).to_string()))
                })
                .expect("a write state names a constructor of the source or the engine");
        };
        let &ids_key::Owner::Object(_, t) = k.owner() else {
            panic!("a constructor is a type's");
        };
        let t = held(t, ids_key::KeyKind::Type);
        (module(&t), named(&t), named(&k))
    };
    let relations = src
        .states
        .iter()
        .map(|(&(r, c), &v)| {
            let r = held(r.raw(), ids_key::KeyKind::Relation);
            ((module(&r), named(&r), ctor(c).2), v)
        })
        .collect();
    let values = src
        .value_states
        .iter()
        .map(|(&c, &v)| (ctor(c), v))
        .collect();
    (relations, values)
}

/// The source of a schema text: one module header, then declarations.
fn source(text: &str) -> Source {
    let items = crate::parse::parse_example(text, Options::default())
        .ok()
        .expect("the schema parses");
    let mut module = String::new();
    let mut decls = Vec::new();
    for item in items {
        match item {
            ast::ExampleItem::Module(m) => module = m.text,
            ast::ExampleItem::Decl(d) => {
                let span = match &d {
                    Decl::Type(t) => t.span,
                    Decl::Relation(r) => r.span,
                    Decl::Set(s) => s.span,
                    Decl::Fn(f) => f.span,
                    Decl::Constraint(c) => c.span,
                    Decl::Check(c) => c.span,
                    Decl::Store(s) => s.span,
                    Decl::Aggregate(a) => a.span,
                };
                decls.push(SourceDecl {
                    module: module.clone(),
                    text: text[span.range()].to_string(),
                });
            }
            _ => panic!("a schema holds only declarations"),
        }
    }
    Source::new(decls).unwrap_or_else(|e| panic!("the schema builds: {e:?}"))
}

fn running() -> Source {
    source(RUNNING)
}

/// Apply the migration text to `src`.
fn migrate(src: &Source, text: &str) -> Result<Source, Vec<String>> {
    let m = parse_migration(text, Options::default())
        .ok()
        .unwrap_or_else(|e| panic!("{text}\ndoes not parse: {e:?}"));
    src.accept(&m, text).map_err(|f| {
        let Failed::Refused(r) = f else {
            panic!("{text}\nthe model fails: {f:?}");
        };
        let mut out: Vec<String> = r.operators.into_iter().map(|d| d.message).collect();
        out.extend(r.recheck.into_iter().map(|d| d.diag.message));
        out
    })
}

fn applies(src: &Source, text: &str) -> Source {
    let next = migrate(src, text)
        .unwrap_or_else(|e| panic!("{text}\nrefused: {e:?}\n{}", printed_or(src)));
    reprints(&next, text);
    next
}

/// Assert that each declaration `src` prints parses as one declaration, and that the printed
/// declarations build and check as a schema of their own.
fn reprints(src: &Source, text: &str) {
    for d in &src.decls {
        let file = format!("{}{}", header(&d.module), d.text);
        let parsed = parse_schema(&file, Options { elisions: true })
            .ok()
            .unwrap_or_else(|e| {
                panic!("{text}\nprints a declaration that does not parse: {e:?}\n{file}")
            });
        assert_eq!(
            1,
            parsed.decls.len(),
            "{text}\nprints more than one declaration as one:\n{file}"
        );
    }
    let fresh = Source::new(src.decls.clone()).unwrap_or_else(|e| {
        panic!(
            "{text}\nprints a schema that does not build: {e:?}\n{}",
            printed_or(src)
        )
    });
    if let Err(e) = fresh.check() {
        panic!(
            "{text}\nprints a schema that does not check: {e:?}\n{}",
            printed_or(src)
        );
    }
}

fn printed_or(src: &Source) -> String {
    src.decls
        .iter()
        .map(|d| format!("[{}] {}", d.module, d.text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn refuses(src: &Source, text: &str, needle: &str) {
    match migrate(src, text) {
        Ok(s) => panic!(
            "{text}\napplied; expected a refusal containing {needle:?}\n{}",
            printed_or(&s)
        ),
        Err(errs) => assert!(
            errs.iter().any(|e| e.contains(needle)),
            "{text}\nno refusal containing {needle:?} in {errs:?}"
        ),
    }
}

/// The text of the declaration of `kind` `name` in module `auth`.
fn decl(src: &Source, kind: &str, name: &str) -> String {
    let i = src
        .find(kind, "auth", name)
        .unwrap_or_else(|| panic!("no {kind} `{name}` in\n{}", printed_or(src)));
    src.decls[i].text.clone()
}

/// Returns each declaration of `src` as its module and its text in token form.
fn flat_decls(src: &Source) -> Vec<(String, String)> {
    src.decls
        .iter()
        .map(|d| (d.module.clone(), token_form(&d.text)))
        .collect()
}

/// The declaration's text with its white space collapsed.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns the tokens of `text` joined by single spaces, its comments dropped.
fn token_form(text: &str) -> String {
    tokens(text)
        .into_iter()
        .map(|(_, r)| &text[r])
        .collect::<Vec<_>>()
        .join(" ")
}

const BADGES: &str = r"
module auth
type Badge { name: Text } = Plain | Color { rgb: I32 }
relation post_badges : Badge key name
relation user_badges : Badge key name
set Simple of post_badges = Plain
";

const WORLD: &str = "module auth
type Region { id: Key regions, parent: Option (Key regions.Settled) on delete clear }
  = Wild
  | Town { mayor: Key people.Living }
type Person { id: Key people, home: Key regions.Town } = Living | Dead
relation regions : Region key id generate sequence
set Settled of regions = Town
relation people : Person key id generate sequence
fn mayor_of (t: Region.Town) -> Key people.Living = t.mayor
constraint mayors_live_at_home =
  from t in regions.Town, p in people.Living
  where t.mayor == key p and p.home != key t
  select t";

/// The first migration of `src`'s module that declares what `src` prints, each declaration
/// prefixed by its verb.
fn replay(src: &Source, module: &str) -> String {
    let mut out = format!("module {module}\nadd module {module}\n");
    for (i, d) in src.decls.iter().enumerate() {
        let verb = match src.parsed(i) {
            Some(Decl::Fn(_) | Decl::Aggregate(_)) => "define ",
            Some(Decl::Store(_)) => "",
            _ => "add ",
        };
        out.push_str(&format!("{verb}{}\n", d.text));
    }
    out
}

#[test]
fn a_printed_schema_replays_as_a_first_migration() {
    let printed = source(&format!(
        "{RUNNING}{}",
        WORLD.trim_start_matches("module auth")
    ));
    let s = applies(&Source::default(), &replay(&printed, "auth"));
    assert_eq!(flat_decls(&printed), flat_decls(&s));
}

/// The running example with the package `geo-1.2.adtx` available to `install`.
fn with_geo() -> Source {
    let mut s = running();
    s.packages.insert(
        "geo-1.2.adtx".into(),
        "type Cell = { lat: F64, lon: F64 }\nfn scale (x: F64) -> F64 = x * 2.0".into(),
    );
    s
}

#[test]
fn install_adds_the_declarations_its_package_holds() {
    let s = applies(
        &with_geo(),
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
    );
    assert_eq!(
        "type Cell = { lat: F64, lon: F64 }",
        s.decls[s.find("type", "geo", "Cell").expect("geo::Cell")].text
    );
    assert!(s.find("fn", "geo", "scale").is_some());
    applies(
        &s,
        "module auth\ndefine fn near (x: F64) -> F64 = geo::scale(x)",
    );
    let t = applies(&s, "module auth\nuninstall geo");
    assert!(t.find("fn", "geo", "scale").is_none());
    refuses(
        &running(),
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
        "the package `geo-1.2.adtx` is not available",
    );
    let mut bad = running();
    bad.packages.insert(
        "geo-1.2.adtx".into(),
        "fn scale (x: F64) -> F64 = nosuch".into(),
    );
    refuses(
        &bad,
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
        "nosuch",
    );
    let mut unparsed = running();
    unparsed
        .packages
        .insert("geo-1.2.adtx".into(), "fn scale (x: F64) -> = x".into());
    refuses(
        &unparsed,
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
        "the package `geo-1.2.adtx` does not parse: ",
    );
}

#[test]
fn revert_of_an_install_removes_the_package_declarations() {
    let s = applies(
        &with_geo(),
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
    );
    let t = applies(&s, "module auth\nrevert 0001");
    assert!(!t.modules.contains("geo"));
    assert!(t.find("fn", "geo", "scale").is_none());
    let u = applies(&s, "module auth\nuninstall geo");
    let u = applies(&u, "module auth\nrevert 0002");
    assert!(u.installed.contains("geo"));
    assert!(u.find("fn", "geo", "scale").is_some());
}

#[test]
fn extensions_install_and_uninstall() {
    let s = applies(
        &with_geo(),
        "module auth\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
    );
    assert!(s.installed.contains("geo"));
    let t = applies(&s, "module auth\nuninstall geo");
    assert!(!t.modules.contains("geo"));
    refuses(
        &running(),
        "module auth\nuninstall geo",
        "`geo` is not an installed extension",
    );
    let mut used = s;
    used.decls.push(SourceDecl {
        module: "auth".into(),
        text: "fn near (x: F64) -> F64 = geo::scale(x)".into(),
    });
    refuses(
        &used,
        "module auth\nuninstall geo",
        "`uninstall geo` is refused while fn `near` names it",
    );
}

const PLACES: &str = "module auth
type Scale = Realm | Town | Spot
type Place { id: Key places, name: Text }
  = Location { parent: Option (Key places.Location), scale: Scale }
  | Faction { agenda: Text }
relation places : Place key id generate sequence
type Npc = { id: Key npcs, location: Option (Key places.Location) on delete clear }
relation npcs : Npc key id generate sequence
fn kind (p: Place) -> Text = match p
  | Location _ -> \"Location\"
  | Faction _ -> \"Faction\"
fn place_name (l: Place.Location) -> Text = l.name
constraint parent_elsewhere =
  from l in places.Location, p in places.Location
  where l.parent == Some { value: key p } and key p == key l
  select l";

#[test]
fn a_script_is_a_write_at_the_schema_before_it() {
    applies(
        &running(),
        "module auth
add constructor Identity.Corp { domain: Text }
  arm display_name: Corp c -> c.domain
  arm login_present: Corp c -> scalar_len(c.domain) == 0
enable identities.Corp
script
  update i in identities.Google where ends_with(i.gid, \"@corp\")
  set Corp { i with domain: i.gid }",
    );
    refuses(
        &running(),
        "module auth\nscript\n  update i in identities.Google set Corp { i with domain: i.gid }",
        "Corp",
    );
}

#[test]
fn adopt_tzdb_changes_no_schema_object() {
    let s = applies(
        &running(),
        "module auth\nadopt tzdb \"2026b\" from \"tzdata-2026b.tzif\"",
    );
    assert_eq!(flat_decls(&running()), flat_decls(&s));
}

#[test]
fn revert_is_refused_for_a_migration_holding_a_script() {
    let s = applies(
        &running(),
        "module auth\nadd index (user) in identities\nscript\n  delete u in users where u.name == \"\"",
    );
    refuses(&s, "module auth\nrevert 0001", "holds a `script`");
}

const SCALES: &str = "module auth
type Scale = Realm | Town
type Place { id: Key places } = Location { name: Text, scale: Scale } | Faction
relation places : Place key id generate sequence unique (name) in Location
check named on places.Location (scalar_len(name) > 0)";

fn ids_of(s: &Source) -> Schema {
    s.schema().unwrap_or_else(|e| panic!("builds: {e:?}"))
}

fn ty(schema: &Schema, name: &str) -> TypeId {
    TypeId(
        schema
            .types
            .iter()
            .position(|t| t.name == name)
            .expect("a type") as u32,
    )
}

fn rel(schema: &Schema, name: &str) -> RelId {
    let m = schema.module_named("auth").unwrap();
    match schema.module(m).values.get(name) {
        Some(&ValueDef::Relation(r)) => r,
        _ => panic!("no relation `{name}`"),
    }
}

/// The canonical token form of `operand` in the last migration of `src`, names as it resolves them.
fn logged_term(src: &Source, operand: &str) -> String {
    let logged = src.log.last().expect("a migration");
    let names = logged
        .names()
        .unwrap_or_else(|ds| panic!("the names resolve: {ds:?}"));
    let at = logged
        .text()
        .find(operand)
        .unwrap_or_else(|| panic!("no {operand:?} in {:?}", logged.text()));
    crate::canon::canonical_term(logged.text(), Span::new(at, at + operand.len()), &names)
        .unwrap_or_else(|u| panic!("{u}"))
}

#[test]
fn the_names_of_a_script_write_resolve() {
    let write = "update i in identities.Google where ends_with(i.gid, \"@corp\")
  set Corp { i with domain: i.gid }";
    let s = applies(
        &running(),
        &format!(
            "module auth
add constructor Identity.Corp {{ domain: Text }}
  arm display_name: Corp c -> c.domain
  arm login_present: Corp c -> scalar_len(c.domain) == 0
enable identities.Corp
script
  {write}"
        ),
    );
    assert_eq!(
        "update i in auth::identities . auth::Google where ends_with ( i . gid , \"@corp\" ) set auth::Corp { i with domain : i . gid }",
        logged_term(&s, write)
    );
}

/// Returns the source after each operator of migration `text` applied to `src`.
fn afters(src: &Source, text: &str) -> Vec<Source> {
    let m = parse_migration(text, Options::default())
        .ok()
        .expect("the migration parses");
    src.record_steps(&m, text)
        .unwrap_or_else(|e| panic!("the migration applies: {e:?}"))
        .into_iter()
        .map(|steps| {
            steps
                .unwrap_or_else(|e| panic!("the operator's steps: {e:?}"))
                .pop()
                .expect("an operator takes a step")
                .after
        })
        .collect()
}

#[test]
fn a_relation_added_then_renamed_is_pending_no_more_and_selects_late_under_its_new_name() {
    let text = "module auth
add type Stamp = { id: Key stamps }
add relation stamps : Stamp key id generate sequence
rename relation stamps to labels";
    let s = afters(&running(), text).pop().expect("the last operator");
    let schema = s.schema().unwrap_or_else(|e| panic!("{e:?}"));
    let labels = schema
        .relations
        .iter()
        .position(|r| r.name == "labels")
        .map(|i| RelId(i as u32))
        .expect("labels is declared");
    assert_eq!(
        (Vec::new(), true),
        (
            schema.ahead.clone(),
            schema.selects_late(RelRef::Declared(labels))
        )
    );
}

#[test]
fn a_source_a_migration_is_being_applied_to_gives_no_committed_schema() {
    let text = "module auth
add type Team = { id: Key teams }
add relation teams : Team key id generate sequence";
    let s = afters(&running(), text).remove(0);
    assert_eq!(
        (
            Err(Uncommitted::Unsettled),
            Err(Failed::Refused(
                "the source is mid-migration or leaves an object without a catalog id".to_string()
            ))
        ),
        (
            s.committed().map(drop),
            crate::signature::bundle(
                &s,
                &format!(
                    "bundle web-1.0 pins 1 ({}) edition \"2026-10\"\nimport auth",
                    "a".repeat(64)
                )
            )
            .map(drop)
        )
    );
}

#[test]
fn a_relation_a_later_operator_adds_is_no_relation_before_it() {
    let text = "module auth
add type Team = { id: Key teams }
add relation teams : Team key id generate sequence";
    let s = afters(&running(), text).remove(0);
    let schema = s.schema().unwrap_or_else(|e| panic!("{e:?}"));
    assert!(schema.relations.iter().all(|r| r.name != "teams"));
    let team = schema
        .types
        .iter()
        .find(|t| t.name == "Team")
        .expect("Team is declared");
    let id = team.field_named(0, "id").expect("Team has field id");
    assert_eq!("Key teams", schema.show_ty(&id.ty));
}

const TWO_X: &str = r#"
module auth
type T { id: Key ts } = A { x: Text } | B { x: Text }
relation ts : T
  key id generate sequence
  unique (x) in A
  default A.x = "a"
"#;

const CTOR_REF: &str = r"
module auth
type U = { id: Key us }
relation us : U key id generate sequence
type T { id: Key ts } = A { o: Key us } | B
relation ts : T key id generate sequence
";

/// Returns the catalog id of the object of `src` that `path` names: `type m::T`, `ctor m::T.C`,
/// `field m::T.f` (a header field), `field m::T.C.f`, `relation m::r` (a stored view's
/// included), `set m::r.S`, `fn m::f` (an aggregate's included), `constraint m::c` (a check's
/// included), `default m::r C.f` or `default m::r f`, or `computed m::r.n`.
pub(crate) fn path_id(src: &Source, path: &str) -> u64 {
    let schema = src.schema().unwrap_or_else(|e| panic!("builds: {e:?}"));
    let found = path_of(&schema, path);
    found.unwrap_or_else(|| panic!("no object `{path}`"))
}

fn path_of(s: &Schema, path: &str) -> Option<u64> {
    let (kind, rest) = path.split_once(' ')?;
    let (m, local) = rest.split_once("::")?;
    let module = s.module(s.module_named(m)?);
    let value = |name: &str| module.values.get(name).copied();
    let rel = |name: &str| match value(name)? {
        ValueDef::Relation(r) => Some(r),
        _ => None,
    };
    let def = |name: &str| module.types.get(name).copied();
    let field = |t: &str, rest: &str| {
        let td = s.ty(def(t)?);
        match rest.split_once('.') {
            Some((c, f)) => td.field(Some(td.ctor_named(c)?), f),
            None => td.field(None, rest),
        }
    };
    let ids = &s.ids();
    match kind {
        "type" => ids.type_id(def(local)?).map(u64::from),
        "ctor" => {
            let (t, c) = local.split_once('.')?;
            ids.ctor_id(s.ty(def(t)?).ctor_named(c)?).map(u64::from)
        }
        "field" => {
            let (t, rest) = local.split_once('.')?;
            ids.field_id(field(t, rest)?).map(u64::from)
        }
        "relation" => match value(local)? {
            ValueDef::Relation(r) => ids.relation_id(r).map(u64::from),
            ValueDef::Function(f) => ids.view_id(f).map(u64::from),
            _ => None,
        },
        "set" => {
            let (r, n) = local.split_once('.')?;
            ids.set_id(rel(r)?, n).map(u64::from)
        }
        "fn" => match value(local)? {
            ValueDef::Function(f) => ids.function_id(f).map(u64::from),
            ValueDef::Aggregate(a) => ids.aggregate_id(a as usize).map(u64::from),
            _ => None,
        },
        "constraint" => match value(local)? {
            ValueDef::Constraint(c) => ids
                .constraint_id(ConstraintIdx::at(c as usize))
                .map(u64::from),
            ValueDef::Check(c) => ids.check_id(CheckIdx::at(c as usize)).map(u64::from),
            _ => None,
        },
        "default" => {
            let (r, f) = local.split_once(' ')?;
            let r = rel(r)?;
            let t = &s.ty(s.relation(r).elem_def).name;
            let f = field(t, f)?;
            ids.default_ids()
                .find(|&((x, g), _)| x == r && g == f)
                .map(|(_, id)| id.raw())
        }
        "computed" => {
            let (r, n) = local.split_once('.')?;
            let r = rel(r)?;
            let at = s.relation(r).computed.iter().position(|c| c.name == n)?;
            ids.computed_id(r, at).map(u64::from)
        }
        _ => None,
    }
}

#[test]
fn a_schema_commits_only_once_its_migration_settles() {
    let text = "module auth
add type Stamp = { id: Key stamps }
add relation stamps : Stamp key id generate sequence";
    let m = parse_migration(text, Options::default())
        .ok()
        .expect("the migration parses");
    let mut s = running();
    s.expecting("auth", &m.operators);
    let committed = |s: &Source| {
        let schema = s.schema().unwrap_or_else(|e| panic!("{e:?}"));
        Committed::new(schema).map(|c| (c.ahead.len(), c.late_sels.len()))
    };
    let pending = committed(&s);
    let mut s = afters(&running(), text).pop().expect("the last operator");
    let declared = committed(&s);
    s.settled();
    assert_eq!(
        [None, None, Some((0, 0))],
        [pending, declared, committed(&s)]
    );
}

#[test]
fn a_script_reads_and_writes_a_relation_its_migration_adds_only_after_the_add() {
    let ty = "add type Stamp = { id: Key stamps, n: I64 }";
    let rel = "add relation stamps : Stamp key id generate sequence";
    let marks = "add type Mark = { id: Key marks, stamp: Key stamps }
add relation marks : Mark key id generate sequence";
    let insert = "script\n  insert stamps { n: 1 }";
    let deref = "script\n  delete m in marks where m.stamp.n == 0";
    let run =
        |ops: &[&str]| migrate(&running(), &format!("module auth\n{}", ops.join("\n"))).map(drop);
    let later = Err(vec![
        "`stamps` is added by a later operator of this migration".to_string(),
    ]);
    assert_eq!(
        [
            Err(vec!["no `stamps` in scope".to_string()]),
            Ok(()),
            later,
            Ok(())
        ],
        [
            run(&[ty, insert, rel]),
            run(&[ty, rel, insert]),
            run(&[ty, marks, deref, rel]),
            run(&[ty, marks, rel, deref]),
        ]
    );
}

#[test]
fn a_script_writes_a_key_of_a_selection_its_migration_adds_only_after_the_set() {
    let world = "module world
add module world
add type Region { id: Key regions } = Wild | Town
add type Person { id: Key people, home: Key regions.Settled } = Living | Dead
add relation regions : Region key id generate sequence
add relation people : Person key id generate sequence";
    let set = "add set Settled of regions = Town";
    let insert = "script\n  insert people.Living { home: regions.key(1) }";
    let run = |ops: &[&str]| {
        migrate(&Source::default(), &format!("{world}\n{}", ops.join("\n"))).map(drop)
    };
    assert_eq!(
        [
            Err(vec![
                "a script may not write field `home` of `Person.Living`: Key regions.Settled has a selection this migration resolves at its end".to_string()
            ]),
            Err(vec![
                "expected Key regions.Town, found Key regions".to_string()
            ]),
        ],
        [run(&[insert, set]), run(&[set, insert])]
    );
}

#[test]
fn a_script_matches_or_passes_a_key_whose_selection_resolves_at_the_migration_end_only_to_read() {
    let world = "module world
add module world
add type Region { id: Key regions } = Wild | Town
add type Person { id: Key people, home: Key regions.Settled, away: Key regions.(Settled | Wild) }
  = Living | Dead
add relation regions : Region key id generate sequence
add relation people : Person key id generate sequence
define fn g (k: Key regions.Settled) -> Bool = true
define fn h (k: Key regions.(Wild | Settled)) -> Bool = true";
    let set = "add set Settled of regions = Town";
    let run = |script: &str| {
        migrate(
            &Source::default(),
            &format!("{world}\nscript\n  {script}\n{set}"),
        )
        .map(drop)
    };
    assert_eq!(
        [
            Err(vec![
                "a script may not match by constructor through Key regions.Settled: it has a selection this migration resolves at its end".to_string()
            ]),
            Err(vec![
                "a script may not give Key regions as Key regions.Settled: it has a selection this migration resolves at its end".to_string()
            ]),
            Err(vec![
                "a script may not give Key regions.Settled as Key regions.(Wild | Settled): it has a selection this migration resolves at its end".to_string()
            ]),
            Ok(()),
            Ok(()),
            Ok(()),
        ],
        [
            run("match people.key(1).home | Wild _ -> skip | Town _ -> skip"),
            run("if g(regions.key(1)) then skip else skip"),
            run("if h(people.key(1).home) then skip else skip"),
            run("if g(people.key(1).home) then skip else skip"),
            run("if h(people.key(1).away) then skip else skip"),
            run("delete p in people where p.home == regions.key(1)"),
        ]
    );
}

/// A failure of the migration model replaying a log is an internal error, never a refusal.
#[test]
fn a_failure_of_the_migration_model_is_an_internal_error() {
    let mut src = Source::default();
    src.modules.insert("auth".to_string());
    src.decls.push(SourceDecl {
        module: "auth".to_string(),
        text: "type T = { x: Nope }".to_string(),
    });
    assert_eq!(
        Err(crate::signature::ReplayError::Broken {
            migration: 1,
            message: "the migration model fails: the source does not lift: no type `Nope`"
                .to_string(),
        }),
        crate::signature::replay_one(&src, 1, "module auth\nadd type U = A").map(drop)
    );
}

/// An operator whose steps over the rows fail is refused at its span, wherever the model applies
/// a migration.
#[test]
fn an_operator_whose_steps_over_the_rows_fail_is_refused() {
    let src = [
        "module auth
add module auth
add type T { id: Key ts } = A { z: Text } | B { z: Text } | C { z: Text, y: Text }
add relation ts : T key id generate sequence
add set S of ts = A | B
add index (z) in ts.S",
        "module auth\nadd set R2 of ts = B | C\nadd index (z) in ts.R2",
    ]
    .into_iter()
    .fold(Source::default(), |s, text| {
        migrate(&s, text).unwrap_or_else(|e| panic!("{text}\n{e:?}"))
    });
    let text = "module auth\ndrop field T.B.z\nadd field T.B.z: Text fill \"q\"";
    let m = parse_migration(text, Options::default())
        .ok()
        .expect("the migration parses");
    let refused = |f: Failed| {
        let Failed::Refused(r) = f else {
            panic!("the model fails: {f:?}");
        };
        let ops: Vec<(&str, String)> = r
            .operators
            .iter()
            .map(|d| (&text[d.span.range()], d.message.clone()))
            .collect();
        (ops, r.recheck.len())
    };
    let want = (
        vec![(
            "add field T.B.z: Text fill \"q\"",
            "the operator checks against the schema the operators before it produce, which does \
             not check: member `B` of `T` has no field `z`"
                .to_string(),
        )],
        0,
    );
    assert_eq!(
        [Some(want.clone()), Some(want.clone()), Some(want)],
        [
            src.accept(&m, text).err().map(refused),
            src.migrate(&m, text).err().map(refused),
            src.record(&m, text, true).err().map(refused),
        ]
    );
}

use super::*;
use crate::privilege::Statement;
use crate::schema::Committed;
use crate::types::{Base, KeyCtors, RelRef};

const GRANTS: &str = r"
module auth
type User = { id: Key users, name: Text }
type Provider = Google | Apple
type OAuthLogin = Google { gid: Text } | Apple { sub: Text }
type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
  | Apple     { sub: Text }
relation users : User key id generate sequence
relation identities : Identity key id generate uuidv7
set OAuth of identities = Google | Apple
";

const OAUTH: &str = r"
module auth
type User = { id: Key users, name: Text }
type Provider = Google | Apple
type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | OAuth     { provider: Provider, sub: Text }
relation users : User key id generate sequence
relation identities : Identity key id generate uuidv7
set Federated of identities = OAuth
";

const SPLIT: &str = "module auth
split constructor Identity.OAuth into Google { gid: Text } | Apple { sub: Text }
  by match
    | OAuth { provider: Google, sub } -> Google { gid: sub }
    | OAuth { provider: Apple, sub }  -> Apple { sub: sub }";

const MERGE: &str = "module auth
merge constructor Identity.(Google | Apple) into Social
  { provider: Provider, sub: Text }
  by match
    | Google g -> Social { provider: Google, sub: g.gid }
    | Apple a  -> Social { provider: Apple, sub: a.sub }";

/// Returns each log grant of `src`, its ids shown as the names of what they name: the role, the
/// privilege, the relation, the constructors (`*` for the whole relation), and for `read` and
/// `update` the fields, `listed` or `frozen`.
fn held(src: &Source) -> Vec<String> {
    let schema = src.schema().expect("the schema builds");
    let ids = &schema.ids();
    let name = |kind: &str, id: u64| {
        let ctor = |c: CtorRef| schema.ty(c.def()).ctor_def(c).name.clone();
        let found = match kind {
            "relation " => ids
                .relation_of(CatRelId::from_raw(id))
                .map(|r| schema.relation(r).name.clone())
                .or_else(|| {
                    ids.view_ids()
                        .find(|&(_, v)| v.raw() == id)
                        .map(|(f, _)| schema.function(f).name.clone())
                }),
            "set " => ids
                .set_of(CatSetId::from_raw(id))
                .map(|(_, n)| n.to_string()),
            "ctor " => ids.ctor_of(CatCtorId::from_raw(id)).map(ctor),
            "field " => ids.field_of(CatFieldId::from_raw(id)).map(|f| {
                let td = schema.ty(f.def());
                let n = &td.field_def(f).name;
                match f.ctor().and_then(|c| td.ctor_at(c)) {
                    Some(c) => format!("{}.{n}", ctor(c)),
                    None => n.clone(),
                }
            }),
            "fn " => ids
                .function_of(CatFunctionId::from_raw(id))
                .map(|f| schema.function(f).name.clone())
                .or_else(|| {
                    ids.aggregate_of(CatFunctionId::from_raw(id))
                        .map(|a| schema.aggregates[a].name.clone())
                }),
            _ => None,
        };
        found.unwrap_or_else(|| format!("#{id}"))
    };
    let target = |t: &GrantTarget| {
        let sel = match &t.sel {
            GrantSel::Whole => "*".to_string(),
            GrantSel::Set(s) => format!("set {}", name("set ", *s)),
            GrantSel::Ctors(cs) => {
                let mut ns: Vec<String> = cs.iter().map(|&c| name("ctor ", c)).collect();
                ns.sort();
                format!("({})", ns.join(" | "))
            }
        };
        format!("{} {sel}", name("relation ", t.relation))
    };
    let fields = |fs: &GrantFields| {
        let mut ns: Vec<String> = fs.ids.iter().map(|&f| name("field ", f)).collect();
        ns.sort();
        let how = if fs.listed { "listed" } else { "frozen" };
        format!("{how} [{}]", ns.join(", "))
    };
    src.grants
        .iter()
        .map(|g| {
            let p = match &g.privilege {
                Granted::Read(t, fs) => format!("read {} {}", target(t), fields(fs)),
                Granted::Update(t, fs) => format!("update {} {}", target(t), fields(fs)),
                Granted::Insert(t) => format!("insert {}", target(t)),
                Granted::Delete(t) => format!("delete {}", target(t)),
                Granted::Retag(a, b, except) if except.is_empty() => {
                    format!("retag {} -> {}", target(a), target(b))
                }
                Granted::Retag(a, b, except) => {
                    let mut pairs: Vec<String> = except
                        .iter()
                        .map(|&(x, y)| format!("{} -> {}", name("ctor ", x), name("ctor ", y)))
                        .collect();
                    pairs.sort();
                    format!(
                        "retag {} -> {} except [{}]",
                        target(a),
                        target(b),
                        pairs.join(", ")
                    )
                }
                Granted::CallFn(f) => format!("call {}", name("fn ", *f)),
            };
            let option = if g.grant_option {
                " with grant option"
            } else {
                ""
            };
            format!("{} {p}{option}", g.role)
        })
        .collect()
}

fn grants() -> Source {
    source(GRANTS)
}

fn oauth() -> Source {
    source(OAUTH)
}

#[test]
fn replaying_the_log_gives_the_same_grants() {
    let s = applies(&oauth(), "module auth\ngrant read identities to support");
    let s = applies(
        &s,
        "module auth\nadd field Identity.EmailPass.verified: Bool fill false",
    );
    let s = applies(&s, "module auth\ngrant read identities.Federated to web");
    let s = applies(&s, SPLIT);
    let mut replayed = (*s.log[0].before()).clone();
    for l in &s.log {
        replayed = applies(&replayed, l.text());
    }
    assert_eq!(s.grants, replayed.grants);
    assert_eq!(held(&s), held(&replayed));
}

/// Returns the requirements of ad hoc `text` over `src` that `role` lacks with grant option,
/// each as its text and privilege.
fn lacking(src: &Source, role: &str, text: &str) -> Vec<(String, &'static str)> {
    use crate::permission::{EffectiveGrants, Mode};
    let program = src
        .check()
        .expect("the source checks")
        .commit()
        .expect("an applied migration settles");
    let schema = program.committed();
    let items = crate::parse::parse_adhoc(text, Options::default())
        .ok()
        .expect("the text parses");
    let checked = check::check_adhoc(&program, &items, &BTreeMap::new())
        .unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let needs =
        crate::permission::tests::first_needs(&program, &checked).expect("requirements analyze");
    let held = EffectiveGrants::of(schema, &src.grants, &[], role);
    needs
        .missing(&held, Mode::Registration)
        .iter()
        .map(|r| r.text(schema))
        .collect()
}

#[test]
fn effective_grants_cover_constructors_a_whole_or_set_grant_gains_later() {
    let s = applies(
        &grants(),
        "module auth\ngrant read identities to web with grant option\ngrant read identities.OAuth to ops with grant option",
    );
    let s = applies(
        &s,
        "module auth\nadd constructor Identity.Github { login: Text }\n  joins identities.OAuth",
    );
    let read = "from i in identities.Github select i.login";
    assert_eq!(Vec::<(String, &str)>::new(), lacking(&s, "web", read));
    assert_eq!(Vec::<(String, &str)>::new(), lacking(&s, "ops", read));
    assert_eq!(
        vec![
            ("reads identities.EmailPass".to_owned(), "read"),
            ("reads identities.EmailPass (id)".to_owned(), "read"),
            ("reads identities.EmailPass (hash)".to_owned(), "read"),
        ],
        lacking(&s, "ops", "from i in identities.EmailPass select i.hash")
    );
}

#[test]
fn a_grant_without_grant_option_or_of_another_role_covers_nothing_at_registration() {
    let s = applies(
        &grants(),
        "module auth\ngrant read identities.EmailPass (email) to web",
    );
    let text = "from i in identities.EmailPass select i.email";
    let want = vec![
        ("reads identities.EmailPass".to_owned(), "read"),
        ("reads identities.EmailPass (id)".to_owned(), "read"),
        ("reads identities.EmailPass (email)".to_owned(), "read"),
    ];
    assert_eq!(want, lacking(&s, "web", text));
    assert_eq!(want, lacking(&s, "ops", text));
    let s = applies(
        &s,
        "module auth\nrevoke read identities.EmailPass (email) from web\ngrant read identities.EmailPass (email) to web with grant option",
    );
    assert_eq!(Vec::<(String, &str)>::new(), lacking(&s, "web", text));
}

#[test]
fn a_dormant_grant_covers_nothing() {
    let mut s = applies(
        &grants(),
        "module auth\ngrant read identities to web with grant option",
    );
    for g in &mut s.grants {
        g.dormant = true;
    }
    assert_eq!(
        vec![
            ("reads identities.EmailPass".to_owned(), "read"),
            ("reads identities.EmailPass (id)".to_owned(), "read"),
            ("reads identities.EmailPass (email)".to_owned(), "read"),
        ],
        lacking(&s, "web", "from i in identities.EmailPass select i.email")
    );
}

#[test]
fn writes_and_retags_name_their_constructors_and_privileges() {
    let s = applies(
        &grants(),
        "module auth\ngrant read identities to web with grant option",
    );
    let got = lacking(
        &s,
        "web",
        "update i in identities.Google set Apple { sub: i.gid }",
    );
    assert!(
        got.contains(&(
            "retags identities.Google to identities.Apple".to_owned(),
            "retag"
        )),
        "{got:?}"
    );
}

#[test]
fn a_grant_target_covers_only_its_relations_constructors_in_the_schema_it_is_read_against() {
    let before = grants();
    let id = |p: &str| path_id(&before, p);
    let (identities, users) = (id("relation auth::identities"), id("relation auth::users"));
    let (email, google, apple) = (
        id("ctor auth::Identity.EmailPass"),
        id("ctor auth::Identity.Google"),
        id("ctor auth::Identity.Apple"),
    );
    let oauth = id("set auth::identities.OAuth");
    let user = id("ctor auth::User.User");
    let target = |relation, sel| GrantTarget { relation, sel };
    let schema = before.schema().expect("the schema");
    let cases = [
        (
            target(identities, GrantSel::Whole),
            vec![email, google, apple],
        ),
        (target(users, GrantSel::Whole), vec![user]),
        (
            target(identities, GrantSel::Ctors([google].into_iter().collect())),
            vec![google],
        ),
        (
            target(
                identities,
                GrantSel::Ctors([google, apple].into_iter().collect()),
            ),
            vec![google, apple],
        ),
        (
            target(identities, GrantSel::Ctors([99_999].into_iter().collect())),
            vec![],
        ),
        (
            target(identities, GrantSel::Ctors([user].into_iter().collect())),
            vec![],
        ),
        (
            target(identities, GrantSel::Set(oauth)),
            vec![google, apple],
        ),
        (target(users, GrantSel::Set(oauth)), vec![]),
        (target(identities, GrantSel::Set(99_998)), vec![]),
        (target(99_997, GrantSel::Whole), vec![]),
    ];
    for (t, want) in cases {
        let want: BTreeSet<u64> = want.into_iter().collect();
        assert_eq!(want, t.ctors(&schema), "{t:?}");
    }
    let after = applies(&before, MERGE);
    let schema = after.schema().expect("the schema");
    let social = path_id(&after, "ctor auth::Identity.Social");
    let merged = [
        (target(identities, GrantSel::Whole), vec![email, social]),
        (
            target(
                identities,
                GrantSel::Ctors([google, apple].into_iter().collect()),
            ),
            vec![],
        ),
        (target(identities, GrantSel::Set(oauth)), vec![social]),
    ];
    for (t, want) in merged {
        let want: BTreeSet<u64> = want.into_iter().collect();
        assert_eq!(want, t.ctors(&schema), "after the merge: {t:?}");
    }
}

#[test]
fn a_target_covers_its_queries_and_the_same_or_fewer_constructors_and_fields() {
    let s = grants();
    let schema = s.schema().unwrap();
    let covers = |p, a, b| {
        let (a, b) = (stored(&schema, p, a), stored(&schema, p, b));
        target_covers(&schema, &NoCalls, p, Some(&a), Some(&b))
    };
    assert!(covers(Privilege::Call, "web-2.4", "web-2.4::q"));
    assert!(!covers(Privilege::Call, "web-2.4", "web-2.5::q"));
    assert!(!covers(
        Privilege::Call,
        "web::q at 1 (x: I64) -> Text",
        "web::q at 2 (x: Text) -> Text"
    ));
    assert!(!covers(
        Privilege::Call,
        "web::q at 1 () -> Text",
        "web::r at 1 () -> Text"
    ));
    assert!(covers(
        Privilege::Read,
        "auth::identities frozen (id, user, Google.gid)",
        "auth::identities.Google (user, Google.gid)"
    ));
    assert!(!covers(
        Privilege::Read,
        "auth::identities.Google (user)",
        "auth::identities.Google (user, Google.gid)"
    ));
    assert!(!covers(
        Privilege::Insert,
        "auth::identities.Google",
        "auth::identities.(Google | Apple)"
    ));
    assert!(target_covers(
        &schema,
        &NoCalls,
        Privilege::Capability(Capability::Monitor),
        None,
        None
    ));
    assert!(!target_covers(
        &schema,
        &NoCalls,
        Privilege::Call,
        None,
        Some(call("web-2.4"))
    ));
}

#[test]
fn a_family_revoke_without_a_signature_matches_whatever_signature_the_row_records() {
    let schema = grants().schema().unwrap();
    let matches = |text: &str, row: &str| {
        let items = crate::parse::parse_adhoc(text, Options::default())
            .ok()
            .expect("the revoke parses");
        let ast::AdhocItem::Revoke(r) = &items[0] else {
            panic!("a revoke");
        };
        deployment_revoke(&schema, text, &r.privileges[0])
            .expect("a deployment privilege")
            .matches(&NoCalls, Privilege::Call, Some(call(row)))
    };
    let row = "web::login_key at 41 (u: Key auth::users) -> Text";
    assert!(matches("revoke call web::login_key from app", row));
    assert!(!matches("revoke call web::other from app", row));
    assert!(!matches("revoke call web::login from app", row));
    assert!(matches(
        "revoke call web::login_key at 41 (u:  Key auth::users) -> Text from app",
        row
    ));
    assert!(!matches(
        "revoke call web::login_key at 42 (u: Key auth::users) -> Text from app",
        row
    ));
    assert!(matches("revoke call web-2.4 from app", "web-2.4"));
    assert!(!matches("revoke call web-2.4 from app", "web-2.4::q"));
    assert!(matches("revoke call web-2.4::q from app", "web-2.4::q"));
}

#[test]
fn a_retag_target_covers_a_retag_between_fewer_constructors() {
    let schema = grants().schema().unwrap();
    let covers = |a, b| {
        let (a, b) = (
            stored(&schema, Privilege::Retag, a),
            stored(&schema, Privilege::Retag, b),
        );
        target_covers(&schema, &NoCalls, Privilege::Retag, Some(&a), Some(&b))
    };
    let whole = "auth::identities -> auth::identities";
    let part = "auth::identities.Google -> auth::identities.Apple";
    assert!(covers(whole, part));
    assert!(!covers(part, whole));
}

#[test]
fn an_option_closes_a_cycle_when_its_grantee_reaches_its_grantor() {
    let schema = grants().schema().unwrap();
    let edge = |grantor, grantee, target| GrantRow {
        grantor,
        grantee,
        privilege: Privilege::Call,
        target,
        grant_option: true,
        dormant: false,
    };
    let closes = |rows: &[GrantRow<'_>], new| closes_option_cycle(&schema, &NoCalls, rows, new);
    let held = edge("a", "b", Some(call("web-2.4")));
    assert!(closes(&[], edge("a", "a", None)));
    assert!(closes(&[held], edge("b", "a", Some(call("web-2.4")))));
    assert!(closes(&[held], edge("b", "a", Some(call("web-2.4::q")))));
    assert!(!closes(&[held], edge("b", "a", Some(call("web-2.5")))));
    assert!(!closes(&[held], edge("a", "c", Some(call("web-2.4")))));
    let no_option = GrantRow {
        grant_option: false,
        ..held
    };
    assert!(!closes(&[no_option], edge("b", "a", Some(call("web-2.4")))));
    let dormant = GrantRow {
        dormant: true,
        ..held
    };
    assert!(closes(&[dormant], edge("b", "a", Some(call("web-2.4")))));
}

fn monitor_row<'a>(grantor: &'a str, grantee: &'a str) -> GrantRow<'a> {
    GrantRow {
        grantor,
        grantee,
        privilege: Privilege::Capability(Capability::Monitor),
        target: None,
        grant_option: true,
        dormant: false,
    }
}

#[test]
fn an_option_supports_a_row_its_grantee_gave_of_the_same_privilege_on_a_covered_target() {
    let schema = grants().schema().unwrap();
    let option = monitor_row("owner", "ann");
    let given = GrantRow {
        grant_option: false,
        ..monitor_row("ann", "bob")
    };
    assert!(option.supports(&schema, &NoCalls, &given));
    assert!(option.keeps(&schema, &NoCalls, &given));
    let unheld = GrantRow {
        grant_option: false,
        ..option
    };
    assert!(!unheld.supports(&schema, &NoCalls, &given));
    assert!(!unheld.keeps(&schema, &NoCalls, &given));
    let other_grantor = monitor_row("cal", "bob");
    assert!(!option.supports(&schema, &NoCalls, &other_grantor));
    let other_privilege = GrantRow {
        privilege: Privilege::Capability(Capability::Cancel),
        ..given
    };
    assert!(!option.supports(&schema, &NoCalls, &other_privilege));
    let other_target = GrantRow {
        target: Some(call("web-2.4")),
        ..given
    };
    assert!(!option.supports(&schema, &NoCalls, &other_target));
}

#[test]
fn a_dormant_option_supports_a_row_but_does_not_keep_it() {
    let schema = grants().schema().unwrap();
    let given = monitor_row("ann", "bob");
    let dormant = GrantRow {
        dormant: true,
        ..monitor_row("owner", "ann")
    };
    assert!(dormant.supports(&schema, &NoCalls, &given));
    assert!(!dormant.keeps(&schema, &NoCalls, &given));
}

#[test]
fn a_role_s_own_option_does_not_keep_a_row_it_gave() {
    let schema = grants().schema().unwrap();
    let given = monitor_row("ann", "bob");
    let own = monitor_row("ann", "ann");
    assert!(own.supports(&schema, &NoCalls, &given));
    assert!(!own.keeps(&schema, &NoCalls, &given));
}

#[test]
fn the_schema_owner_s_option_supports_nothing_that_can_be_orphaned() {
    let schema = grants().schema().unwrap();
    let option = monitor_row("web", "owner");
    let given = monitor_row("owner", "bob");
    assert!(!option.supports(&schema, &NoCalls, &given));
    assert!(option.keeps(&schema, &NoCalls, &given));
}

/// Returns the target a row of `privilege` with target text `text` holds: a call target as a
/// stored row reads it, a relation target as a grant in a migration of `auth` resolves it.
fn stored(schema: &Schema, privilege: Privilege, text: &str) -> RowTarget {
    if privilege == Privilege::Call {
        return RowTarget::deployed(schema, privilege, text).expect("the text reads as a target");
    }
    let text = format!("{privilege} {text}");
    let p = crate::parse::parse_privilege(&text)
        .ok()
        .expect("the target parses");
    let (stated, _) = grant::log_privileges(
        schema,
        "auth",
        &[p],
        Statement::Grant,
        Span::new(0, text.len()),
    )
    .expect("the target resolves");
    RowTarget::Granted(stated[0].granted().clone())
}

/// Returns the call target of a stored row with target text `text`, held for the test's life.
fn call(text: &str) -> &'static RowTarget {
    Box::leak(Box::new(if family_query(text).is_some() {
        RowTarget::Family(text.to_owned())
    } else {
        RowTarget::Bundle(text.to_owned())
    }))
}

/// Signatures read by the schema at the version each target writes, and one bundle's query.
struct FamilyAt(Vec<(u64, Committed)>, Ids);

impl CallSignatures for FamilyAt {
    fn declares(&self, _: &str, _: &str) -> Option<bool> {
        None
    }

    fn family(&self, target: &str) -> Option<Ids> {
        let s = crate::signature::family_signature(target)?;
        let (_, schema) = self.0.iter().find(|(v, _)| *v == s.at)?;
        crate::signature::signature_ids(schema, &s).ok()
    }

    fn query(&self, bundle: &str, query: &str) -> Option<Ids> {
        (bundle == "web-2.4" && query == "q").then(|| self.1.clone())
    }
}

const SIG_SHOP: &str = "module shop\nadd module shop\nadd type Kind = A | B { n: I64 }\nadd type Item = { id: Key items, kind: Kind }\nadd relation items : Item key id\n";

fn sig_source(ops: &[&str]) -> Source {
    let mut s = Source::default();
    for text in ops {
        let file = parse_migration(text, Options::default())
            .ok()
            .expect("the migration parses");
        s = s.migrate(&file, text).expect("the migration applies");
    }
    s
}

fn ids_at(schema: &Committed, target: &str) -> Ids {
    let s = crate::signature::family_signature(target).expect("a family target");
    crate::signature::signature_ids(schema, &s).expect("the signature reads")
}

#[test]
fn a_printed_family_target_reads_back_as_the_same_ids() {
    let schema = sig_source(&[SIG_SHOP]).committed().unwrap();
    let item = schema.module(schema.module_named("shop").unwrap()).types["Item"];
    let rel = schema
        .relations
        .iter()
        .position(|r| r.name == "items")
        .unwrap();
    let key = Ty::Key {
        rel: RelRef::Declared(RelId(rel as u32)),
        ctors: KeyCtors::All,
    };
    let result = Ty::Set(Box::new(Ty::Record(Fields::new([
        (
            "i".to_owned(),
            Ty::Data {
                def: item,
                args: Vec::new(),
                ctors: None,
            },
        ),
        ("k".to_owned(), key.clone()),
    ]))));
    let params = vec![("u".to_owned(), key.clone())];
    let target = crate::signature::family_target(&schema, "web", "q", 1, &params, &result);
    assert_eq!(
        "web::q at 1 (u: Key shop::items) -> Set { i: shop::Item, k: Key shop::items }",
        target
    );
    assert_eq!(Ids::of(&schema, &[key], &result), ids_at(&schema, &target));
}

#[test]
fn a_rename_keeps_the_ids_and_a_constructor_or_field_change_does_not() {
    let source = sig_source(&[SIG_SHOP]);
    let target = "web::q at 1 () -> shop::Item";
    let before = ids_at(&source.committed().unwrap(), target);
    let renamed = sig_source(&[SIG_SHOP, "module shop\nrename type Item to Thing\n"]);
    assert_eq!(
        before,
        ids_at(
            &renamed.committed().unwrap(),
            "web::q at 2 () -> shop::Thing"
        )
    );
    let widened = sig_source(&[SIG_SHOP, "module shop\nadd constructor Kind.C\n"]);
    assert_ne!(
        before,
        ids_at(
            &widened.committed().unwrap(),
            "web::q at 2 () -> shop::Item"
        ),
        "a nested named type's new constructor changes the signature"
    );
    let other = sig_source(&[
        SIG_SHOP,
        "module shop\nadd type Other = { id: I64, kind: Kind }\n",
    ]);
    assert_ne!(
        before,
        ids_at(&other.committed().unwrap(), "web::q at 2 () -> shop::Other"),
    );
}

#[test]
fn a_key_is_its_relation_and_selection_whatever_the_relation_gains() {
    let source = sig_source(&[SIG_SHOP]);
    let target = "web::q at 1 (u: Key shop::items) -> Text";
    let before = ids_at(&source.committed().unwrap(), target);
    let changed = sig_source(&[
        SIG_SHOP,
        "module shop\nadd field Item.note: Text fill \"\"\n",
    ]);
    assert_eq!(
        before,
        ids_at(
            &changed.committed().unwrap(),
            "web::q at 2 (u: Key shop::items) -> Text"
        ),
    );
}

#[test]
fn a_parameter_name_is_not_part_of_the_ids() {
    let schema = sig_source(&[SIG_SHOP]).committed().unwrap();
    assert_eq!(
        ids_at(&schema, "web::q at 1 (a: I64) -> Text"),
        ids_at(&schema, "web::q at 1 (b: I64) -> Text"),
    );
    assert_ne!(
        ids_at(&schema, "web::q at 1 (a: I64) -> Text"),
        ids_at(&schema, "web::q at 1 (a: Text) -> Text"),
    );
    assert_ne!(
        ids_at(&schema, "web::q at 1 () -> { a: I64 }"),
        ids_at(&schema, "web::q at 1 () -> { b: I64 }"),
    );
}

#[test]
fn a_signature_writes_a_schema_type_as_module_and_name() {
    let schema = sig_source(&[SIG_SHOP]).committed().unwrap();
    let s = crate::signature::family_signature("web::q at 1 () -> Item").unwrap();
    let reason = "no type `Item`";
    adtb_testkit::refused_as(
        crate::signature::signature_ids(&schema, &s).map(|_| ()),
        &reason.to_string(),
        reason,
    );
    assert!(crate::signature::family_signature("web::q").is_none());
}

#[test]
fn a_family_target_covers_by_ids_and_counts_an_unread_one_as_supported_only() {
    let schema = sig_source(&[SIG_SHOP]).committed().unwrap();
    let int = Ids::of(&schema, &[Ty::Base(Base::I64)], &Ty::Base(Base::Text));
    let calls = FamilyAt(vec![(1, schema.clone()), (2, schema.clone())], int);
    let family = "web::q at 1 (x: I64) -> Text";
    let covers = |by, row| {
        target_covers(
            &schema,
            &calls,
            Privilege::Call,
            Some(call(by)),
            Some(call(row)),
        )
    };
    assert!(covers(family, "web::q at 2 (y: I64) -> Text"));
    assert!(!covers(family, "web::q at 2 (x: Text) -> Text"));
    assert!(covers(family, "web-2.4::q"));
    assert!(!covers("web::q at 1 (x: Text) -> Text", "web-2.4::q"));
    assert!(!covers(family, "api-2.4::q"));
    assert!(
        !covers(family, "web-2.5::q"),
        "an unread bundle is not covered"
    );

    let row = |grantor, grantee, target| GrantRow {
        grantor,
        grantee,
        privilege: Privilege::Call,
        target: Some(call(target)),
        grant_option: true,
        dormant: false,
    };
    let holder = row("owner", "ann", family);
    let unread = row("ann", "bob", "web-2.5::q");
    assert!(holder.supports(&schema, &calls, &unread));
    assert!(!holder.keeps(&schema, &calls, &unread));
    assert!(holder.supports(&schema, &calls, &row("ann", "bob", "web-2.4::q")));
    assert!(!holder.supports(&schema, &calls, &row("ann", "bob", "api-2.4::q")));
}

#[test]
fn a_whole_bundle_row_is_a_known_shape_to_a_family_row() {
    let schema = grants().committed().unwrap();
    let row = |grantor, grantee, target| GrantRow {
        grantor,
        grantee,
        privilege: Privilege::Call,
        target: Some(call(target)),
        grant_option: true,
        dormant: false,
    };
    let family = "web::q at 2 (n: I64) -> Set Text";
    let option = row("owner", "ann", family);
    assert!(!option.supports(&schema, &NoCalls, &row("ann", "cid", "mine-1.0")));
    assert!(!option.supports(&schema, &NoCalls, &row("ann", "cid", "nohyphen::q")));
    assert!(!option.supports(&schema, &NoCalls, &row("ann", "cid", "fn shop::names")));
    assert!(option.supports(&schema, &NoCalls, &row("ann", "cid", "web-1.0::q")));

    let closes = |held, new| closes_option_cycle(&schema, &NoCalls, &[held], new);
    assert!(!closes(
        row("g", "owner", family),
        row("owner", "g", "fn shop::names")
    ));
    assert!(!closes(
        row("g", "owner", family),
        row("owner", "g", "mine-1.0")
    ));
    assert!(closes(
        row("g", "owner", family),
        row("owner", "g", "web-1.0")
    ));
}

/// Returns every relation grant of a shape the printer writes on a relation of `schema`: each
/// relation whole and on every set of its constructors, or with more than four each one, the
/// first and last and all but the first; a `read` and an `update` with all covered fields or one,
/// listed and frozen; an `insert`, a `delete`, a retag between any two targets of one relation
/// with and without every other pair excepted, and a retag to the next relation.
fn printed_grants(schema: &Schema) -> Vec<Granted> {
    let ids = schema.ids();
    let (mut out, mut wholes) = (Vec::new(), Vec::new());
    for (rel, id) in ids.relation_ids() {
        let def = schema.relation(rel).elem_def;
        let ctors: Vec<u64> = ids.type_ctor_ids(def).map(|(_, c)| c.raw()).collect();
        let n = ctors.len();
        let mut sets: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
        if n <= 4 {
            sets = (1..1usize << n)
                .map(|mask| (0..n).filter(|i| mask & 1 << i != 0).collect())
                .collect();
        } else {
            sets.extend([vec![0, n - 1], (1..n).collect()]);
        }
        let mut targets = vec![(GrantSel::Whole, ctors.clone())];
        for set in sets {
            let cs: Vec<u64> = set.into_iter().map(|i| ctors[i]).collect();
            targets.push((GrantSel::Ctors(cs.iter().copied().collect()), cs));
        }
        let target = |sel: &GrantSel| GrantTarget {
            relation: id.raw(),
            sel: sel.clone(),
        };
        wholes.push((target(&GrantSel::Whole), ctors[0]));
        for (sel, cs) in &targets {
            let fields: Vec<u64> = ids
                .type_field_ids(def)
                .filter(|(f, _)| {
                    f.ctor().is_none_or(|c| {
                        let c = schema.ty(def).ctor_at(c).expect("a constructor");
                        cs.contains(&ids.ctor_id(c).expect("a constructor id").raw())
                    })
                })
                .map(|(_, f)| f.raw())
                .collect();
            let lists = std::iter::once(fields.clone()).chain(fields.iter().map(|&f| vec![f]));
            for (list, listed) in lists.flat_map(|l| [(l.clone(), true), (l, false)]) {
                let fs = GrantFields {
                    ids: list.into_iter().collect(),
                    listed,
                };
                out.push(Granted::Read(target(sel), fs.clone()));
                out.push(Granted::Update(target(sel), fs));
            }
            out.push(Granted::Insert(target(sel)));
            out.push(Granted::Delete(target(sel)));
            for (to, ds) in &targets {
                let pairs = cs.iter().flat_map(|&x| ds.iter().map(move |&y| (x, y)));
                let except = pairs.filter(|(x, y)| x != y).collect();
                out.push(Granted::Retag(target(sel), target(to), except));
                out.push(Granted::Retag(
                    target(sel),
                    target(to),
                    Ascending::default(),
                ));
            }
        }
    }
    for (a, b) in wholes.iter().zip(&wholes[1..]) {
        let except = [(a.1, b.1)].into_iter().collect();
        out.push(Granted::Retag(a.0.clone(), b.0.clone(), except));
    }
    out
}

#[test]
fn every_target_the_printer_writes_reads_back_as_a_stored_row_only_on_an_engine_relation() {
    let schema = grants().schema().unwrap();
    let ids = schema.ids();
    let mut shapes = BTreeSet::new();
    for g in printed_grants(&schema) {
        let text = g.target_text(&schema).expect("a target prints");
        let mut marks = Vec::new();
        let (targets, fields) = match &g {
            Granted::Read(t, fs) | Granted::Update(t, fs) => (vec![t], Some(fs)),
            Granted::Insert(t) | Granted::Delete(t) => (vec![t], None),
            Granted::Retag(a, b, except) => {
                marks.push((!except.is_empty(), "excepted pairs"));
                marks.push((a.relation != b.relation, "two relations"));
                (vec![a, b], None)
            }
            Granted::CallFn(_) => unreachable!("the search writes relation grants"),
        };
        let engine = targets.iter().all(|t| {
            let rel = ids.relation_of(CatRelId::from_raw(t.relation));
            schema
                .module(schema.relation(rel.expect("a relation")).module)
                .engine
        });
        let read = RowTarget::deployed(&schema, g.privilege(), &text);
        let want = engine.then(|| RowTarget::Granted(g.clone()));
        assert_eq!(want, read, "{} {text}", g.privilege());
        let noted = format!("{text} -- as printed");
        let noted = RowTarget::deployed(&schema, g.privilege(), &noted);
        assert_eq!(None, noted, "{} {text}", g.privilege());
        for t in targets {
            let several = matches!(&t.sel, GrantSel::Ctors(cs) if cs.len() > 1);
            marks.push((several, "several constructors"));
        }
        if let Some(fs) = fields {
            marks.push((fs.listed, "listed fields"));
            for &f in &fs.ids {
                let f = ids.field_of(CatFieldId::from_raw(f)).expect("a field");
                let named = f.ctor().is_some() && schema.ty(f.def()).ctors().len() > 1;
                marks.push((named, "a constructor's field"));
            }
        }
        shapes.extend(
            marks
                .into_iter()
                .map(|(holds, shape)| (engine, holds, shape)),
        );
    }
    assert_eq!(20, shapes.len(), "{shapes:?}");
    for text in [
        "",
        "catalog::roles to web",
        "catalog::roles.Nothing",
        "catalog::roles  frozen (name)",
    ] {
        assert_eq!(
            None,
            RowTarget::deployed(&schema, Privilege::Read, text),
            "{text}"
        );
    }
}

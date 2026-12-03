use super::*;
use crate::parse::{Options, parse_adhoc, parse_schema};
use crate::schema::build;
use crate::span::FileId;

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

fn adhoc(src: &str) -> Result<BTreeSet<String>, Vec<String>> {
    let file = parse_schema(RUNNING, Options::default()).ok().unwrap();
    let schema = build(&[(FileId(0), file)]).unwrap();
    let items = parse_adhoc(src, Options::default()).ok().unwrap();
    check_adhoc(&schema, &items).map_err(|ds| ds.into_iter().map(|d| d.message).collect())
}

#[test]
fn adhoc_free_names_are_parameters() {
    let params = adhoc("from i in identities where i.user == u select i").unwrap();
    assert_eq!(
        params.into_iter().collect::<Vec<_>>(),
        vec!["u".to_string()]
    );
    assert_eq!(
        Err(vec!["no `frob` in scope".to_string()]),
        adhoc("from i in identities select frob(i)")
    );
}

#[test]
fn writes_bind_rows() {
    adhoc("update g in identities.Google where g.user == u set Google { g with gid: g2 }").unwrap();
    assert_eq!(
        Err(vec![
            "`g` names no row bound here; write `in` and its source".to_string()
        ]),
        adhoc("update g set Google { g with gid: g2 }")
    );
    adhoc(
        "insert identities.Google { user: u, gid: g } unless conflict on (gid) in Google else update old set Google { old with user: new.user }",
    )
    .unwrap();
    adhoc("transact\n  let u = insert users { name: n }\n  return key u").unwrap();
    assert_eq!(
        Err(vec!["no `nowhere` in scope".to_string()]),
        adhoc("insert nowhere { name: n }")
    );
}

#[test]
fn root_principal_resolves_from_empty_imports_and_the_prelude() {
    let file = parse_schema(
        "module identity\ntype Principal = EndUser { level: I8 } | Service { name: Text } | Anonymous",
        Options::default(),
    )
    .ok()
    .unwrap();
    for custom in [false, true] {
        let files = if custom {
            vec![(FileId(0), file.clone())]
        } else {
            Vec::new()
        };
        let schema = build(&files).unwrap();
        let name = QName {
            module: None,
            name: Ident {
                text: "Principal".into(),
                span: Span::default(),
            },
        };
        let expected = Ok(TypeName::Decl(schema.principal));
        assert_eq!(expected, schema.lookup_type(crate::schema::PRELUDE, &name));
        for vis in [
            Visible::of(Vec::new()),
            Visible::all(&schema),
            Visible::module(crate::schema::PRELUDE),
        ] {
            assert_eq!(
                expected,
                lookup_type(&schema, &vis, &name).map_err(|e| e.to_string()),
                "custom={custom}, {vis:?}"
            );
        }
        if custom {
            let qualified = QName {
                module: Some(Ident {
                    text: "identity".into(),
                    span: Span::default(),
                }),
                ..name
            };
            assert_eq!(
                Err("module `identity` declares no type `Principal`".into()),
                lookup_type(&schema, &Visible::of(Vec::new()), &qualified)
                    .map_err(|e| e.to_string())
            );
        } else {
            assert_eq!(schema.principal, schema.prelude().principal());
            assert_eq!(
                Some(37),
                schema.ids().type_id(schema.principal).map(u64::from)
            );
        }
    }
}

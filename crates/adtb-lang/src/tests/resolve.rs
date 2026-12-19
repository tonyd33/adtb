use super::*;
use crate::parse::{Options, parse_schema};
use crate::schema::build;
use crate::span::{FileId, Span};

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
            vec![(FileId::FIRST, file.clone())]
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

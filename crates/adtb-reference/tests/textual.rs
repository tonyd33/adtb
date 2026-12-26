//! The textual syntax of values: printing, reading at a known type, and versioned documents.

extern crate adtb_heap_cap as _;

use std::collections::BTreeSet;

use adtb_lang::textual::Form;
use adtb_reference::Value;
use adtb_reference::textual::{self, Document, Header};
use adtb_testkit::Rng;
use adtb_testkit::draw::draw;
use adtb_testkit::fixture::*;

const SCHEMA: &str = r"
type User = { id: Key users, name: Text }
relation users : User key id generate sequence
type Member = { user: Key users, team: Text }
relation members : Member key (user, team)
type Login { id: Key logins, user: Key users }
  = Password { hash: Bytes }
  | Social   { sub: Text, at: Instant }
relation logins : Login key id generate uuidv7
type Email = new Text
type Cents = new I64
type Profile = { user: Key users, email: Email }
relation profiles : Profile key user
type Stage ordered = Draft | Sent { at: I64 } | Paid { at: I64, ref: Text }
type Pair a = { left: a, right: a }
";

fn fixture() -> Fixture {
    Fixture::new(SCHEMA)
}

fn print(f: &Fixture, v: &Value, ty: &str) -> String {
    textual::print(f.schema(), v, &f.ty(ty)).unwrap_or_else(|e| panic!("at {ty}: {e}"))
}

#[test]
fn a_parse_error_says_where() {
    let f = fixture();
    let e = textual::parse(f.schema(), "[1, x]", &f.ty("Set I64")).unwrap_err();
    assert_eq!(4, e.offset);
}

const HASH: &str = "c7f2000000000000000000000000000000000000000000000000000000000001";

#[test]
fn a_document_states_its_edition_and_version() {
    let f = fixture();
    let doc = format!(
        "text 2026-10 pins 42 ({HASH})\ndata users\nUser {{ id: users.key(4), name: \"bo\" }}\nUser {{ id: users.key(3), name: \"ann\" }}\n"
    );
    let d = textual::read_document(f.schema(), &doc).unwrap();
    assert_eq!(
        Some(Header {
            edition: "2026-10".into(),
            version: 42,
            hash: HASH.into(),
        }),
        d.header
    );
    assert_eq!(f.rel("users"), d.relation);
    assert_eq!(2, d.rows.len());
    let printed = textual::print_document(f.schema(), &d).expect("the document prints");
    assert_eq!(
        format!(
            "text 2026-10 pins 42 ({HASH})\ndata app::users\nUser {{ id: users.key(3), name: \"ann\" }}\nUser {{ id: users.key(4), name: \"bo\" }}\n"
        ),
        printed
    );
    assert_eq!(Ok(d), textual::read_document(f.schema(), &printed));
}

#[test]
fn a_document_without_a_header_is_at_the_readers_version() {
    let f = fixture();
    let d = textual::read_document(f.schema(), "data members\n").unwrap();
    assert_eq!(None, d.header);
    assert_eq!(f.rel("members"), d.relation);
    assert!(d.rows.is_empty());
    let d = Document {
        header: None,
        relation: f.rel("users"),
        rows: BTreeSet::from([Value::Ctor(
            0,
            vec![("id".into(), key(1)), ("name".into(), text("a"))],
        )]),
    };
    let printed = textual::print_document(f.schema(), &d).expect("the document prints");
    assert_eq!(
        "data app::users\nUser { id: users.key(1), name: \"a\" }\n",
        printed
    );
    assert_eq!(Ok(d), textual::read_document(f.schema(), &printed));
}

#[test]
fn a_malformed_document_is_refused() {
    let f = fixture();
    for (doc, offset, message) in [
        ("", 0, "expected a name"),
        ("data nowhere\n", 4, "no `nowhere` in scope"),
        (
            "text 2026-10 pins 42 (c7f2)\ndata users\n",
            22,
            "expected a hash of 64 hex digits",
        ),
        (
            "text 2026 pins 42 ({HASH})\ndata users\n",
            9,
            "expected an edition, `YYYY-MM`",
        ),
        (
            "text 2026-10 42 ({HASH})\ndata users\n",
            13,
            "expected a name",
        ),
        (
            "data users\nUser { id: users.key(1) }\n",
            36,
            "field `name` is missing",
        ),
        (
            "data users\nMember { user: users.key(1), team: \"x\" }\n",
            11,
            "`Member` is not a constructor of this type",
        ),
    ] {
        let doc = doc.replace("{HASH}", HASH);
        let expected = textual::ParseError {
            offset,
            message: message.to_string(),
        };
        adtb_testkit::refused_as(
            textual::read_document(f.schema(), &doc),
            &expected,
            &format!("at byte {offset}: {message}"),
        );
    }
}

const TYPES: &[&str] = &[
    "I8",
    "I16",
    "I32",
    "I64",
    "Decimal 0",
    "Decimal 2",
    "Decimal 38",
    "F32",
    "F64",
    "Text",
    "Bytes",
    "SortKey",
    "Instant",
    "Date",
    "Time",
    "DateTime",
    "ZonedDateTime",
    "Duration",
    "Period",
    "Bool",
    "Option I64",
    "Option (Option Text)",
    "Result Text I64",
    "Stage",
    "Tag Stage",
    "Tag Login",
    "User",
    "Member",
    "Login",
    "Profile",
    "Pair (Set (Decimal 1))",
    "Email",
    "Cents",
    "Uuid",
    "Span Instant",
    "Span I64",
    "Key users",
    "Key members",
    "Key logins",
    "Key profiles",
    "Set I64",
    "Set (Set Text)",
    "Set User",
    "Set ZonedDateTime",
    "{ a: I64, b: Text }",
    "{}",
    "Okay | Bad { why: Text, at: Date }",
    "Principal",
    "Fault",
    "Rounding",
    "()",
    "Login.Social",
    "Set (Key logins)",
];

#[test]
fn print_then_parse_gives_the_value_back_for_every_type() {
    let f = fixture();
    let mut rng = Rng::new(0x00ad_7b00);
    for name in TYPES {
        let ty = f.ty(name);
        let form = Form::of(f.schema(), &ty);
        for i in 0..300 {
            let v: Value = draw(&mut rng, &form);
            let printed = print(&f, &v, name);
            let back = textual::parse(f.schema(), &printed, &ty).unwrap_or_else(|e| {
                panic!("draw {i}: `{printed}` does not read back at {name}: {e}")
            });
            assert_eq!(v, back, "draw {i}: `{printed}` at {name}");
            assert_eq!(
                printed,
                print(&f, &back, name),
                "draw {i}: equal values print identically"
            );
        }
    }
}

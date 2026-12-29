use super::*;
use crate::schema::Generator;

const WRITES: &str = r#"
type Login { id: Key logins, user: Key users on delete cascade }
  = Active  { identity: Key identities on delete retag Revoked {} }
  | Revoked { at: Instant }
relation logins : Login
  key id generate sequence
  default Revoked.at = generate clock
type Badge = { id: Key badges, owner: Key users on delete restrict, label: Text }
relation badges : Badge key id generate sequence
type Import { id: Key imports } = Email { user: Key users, addr: Text, h: Bytes }
                                | Oauth { user: Key users, sub: Text }
relation imports : Import key id generate sequence
type Note = { id: Key notes, author: Option (Key users) on delete clear, body: Text }
relation notes : Note key id generate sequence
relation google_rejects : RejectedRow key (load, line)
type Address = US { zip: Text, street: Text } | Intl { country: Text, postcode: Text }
type Customer = { id: Key customers, name: Text, address: Address }
relation customers : Customer key id generate sequence
type Counter = { id: Key counters, n: I64, label: Text }
relation counters : Counter key id generate sequence
  default n = 0
  default label = "x"
type Shape { id: Key shapes } = Circle { r: I64 } | Ring { r: I64, w: I64 }
relation shapes : Shape key id generate sequence
type Label = { id: Key tags, name: Text }
relation tags : Label key id generate sequence unique (lower(name))
fn lookup (email: Text) -> Text = lower(email)
fn rehash (h: Bytes) -> Bytes = h
"#;

fn wschema() -> Committed {
    schema(WRITES).expect("the write schema builds")
}

/// The named field of a constructor term.
fn field(terms: &Terms, t: Tm, name: &str) -> Tm {
    let Kind::Ctor { fields, .. } = terms.kind(t) else {
        panic!("a constructor, found {:?}", terms.kind(t));
    };
    fields
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, t)| *t)
        .unwrap_or_else(|| panic!("no field `{name}` in {fields:?}"))
}

#[test]
fn a_retag_action_is_elaborated_per_relation() {
    let s = wschema();
    let compiled = check_schema(&s).expect("checks");
    let p = compiled.program();
    let logins = rel_id(&s, "logins");
    let tm = p.retags[&logins];
    let Kind::Lam(x, body) = p.terms.kind(tm) else {
        panic!("a lambda");
    };
    assert!(matches!(p.terms.kind(*body), Kind::Ctor { ctor: 1, .. }));
    assert_eq!(
        p.terms.kind(field(&p.terms, *body, "at")),
        &Kind::Fresh(Generator::Clock, logins)
    );
    let Kind::Field(base, _) = p.terms.kind(field(&p.terms, *body, "user")) else {
        panic!("the header is copied");
    };
    assert_eq!(p.terms.kind(*base), &Kind::Var(*x));
}

fn feed(text: &str) -> Result<(RelId, CtorSet), String> {
    let s = wschema();
    let items = parse_example(text, Options::default())
        .ok()
        .expect("parses");
    let Some(ExampleItem::BundleItem(BundleItem::Feed(f))) = items.into_iter().next() else {
        panic!("{text}\nis not a feed");
    };
    let module = s.module_named("auth").expect("module auth");
    check_feed(&s, module, &f).map_err(|d| d.message)
}

#[test]
fn a_feed_resolves_over_the_modules_its_bundle_sees() {
    let auth = parse_schema(&source(""), Options::default())
        .ok()
        .expect("module auth parses");
    let billing = parse_schema(
        "module billing\ntype Payout = { id: Key payouts, cents: I64 }\nrelation payouts : Payout key id generate sequence\n",
        Options::default(),
    )
    .ok()
    .expect("module billing parses");
    let s = build(&[(FileId::FIRST, auth), (FileId::from_raw(1), billing)])
        .unwrap_or_else(|ds| panic!("the schema builds: {ds:?}"));
    let text = "feed payout_changes of payouts";
    let items = parse_example(text, Options::default())
        .ok()
        .expect("parses");
    let Some(ExampleItem::BundleItem(BundleItem::Feed(f))) = items.into_iter().next() else {
        panic!("not a feed");
    };
    let module = |n: &str| s.module_named(n).expect("a module");
    let vis = Visible::of(vec![module("auth"), module("billing")]);
    let (rel, _) = check_feed_in(&s, vis, &f).unwrap_or_else(|d| panic!("refused: {d:?}"));
    assert_eq!("payouts", s.relation(rel).name);
    assert_eq!(
        Err(Diag::new(
            Span::new(text.find("payouts").unwrap(), text.len()),
            "no `payouts` in scope"
        )),
        check_feed(&s, module("auth"), &f).map(|_| ())
    );
}

#[test]
fn a_feed_names_no_volatile_relation() {
    assert_eq!(
        Err("a feed must not name a volatile relation".to_string()),
        feed("feed sessions_changes of sys::sessions")
    );
    let (_, ctors) = feed("feed identity_changes of identities.(Google | Apple)")
        .unwrap_or_else(|e| panic!("refused: {e}"));
    assert_eq!(2, ctors.len());
    assert_eq!(
        Err("no `nosuch` in scope".to_string()),
        feed("feed nothing of nosuch")
    );
}

/// A text checked under a spend is new, and one checked with none is one a database holds.
#[test]
fn only_a_new_text_is_refused_a_load_of_several_files_with_rejects_keyed_without_their_file() {
    let extra = "type G = { n: I64, label: Text }\n";
    for (path, refused) in [("g/*.csv", true), ("g?.csv", true), ("g.csv", false)] {
        let text = format!(
            "insert counters from (from r in read_csv({path:?}, G) select Counter {{ n: r.n, label: r.label }}) rejects into google_rejects"
        );
        let extra = format!("{WRITES}{extra}");
        adhoc_over(&extra, &text).unwrap_or_else(|e| panic!("{text}\nheld, refused: {e:?}"));
        let _spend = limit::Spend::of_tokens(limit::tokens(&text));
        let new = adhoc_over(&extra, &text).map(drop);
        let want = "`rejects into` a relation keyed without `source` takes no load of files a pattern names, since each file numbers its records from 1; declare `google_rejects` with `key (load, source, line)`";
        let want = if refused {
            Err(vec![want.to_owned()])
        } else {
            Ok(())
        };
        assert_eq!(want, new, "{text}");
    }
}

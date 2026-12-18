use super::*;
use crate::norm::NormalAdhoc;

#[test]
fn adhoc_items_without_terms_leave_the_others_in_order() {
    let (_, a) = adhoc(
        &[],
        "temp relation raw : { a: I64 }\nfrom u in users select u.name\ncompact into \"c.adt\"\nfrom p in posts select p.title",
    )
    .unwrap();
    assert_eq!(2, a.items.len());
}

fn long_list(n: i64, row: impl Fn(i64) -> String) -> String {
    let rows: Vec<String> = (1..=n).map(row).collect();
    format!("[{}]", rows.join(", "))
}

const PAST_THE_NORMALISER: &str = "the text expands past this build's limits";

/// Assert the checker refuses `text`, over parameters `n: I64` and `m: I64`, past this build's
/// limits.
fn past_the_limits(what: &str, text: &str) {
    let got = adhoc(&[("n", "I64"), ("m", "I64")], text).map(drop);
    assert_eq!(Err(vec![PAST_THE_NORMALISER.to_owned()]), got, "{what}");
}

/// Assert the checker refuses `text` past the spend of checking it.
fn past_the_spend(what: &str, text: &str) {
    let got = adhoc(&[], text).map(drop);
    let spent = "the text spends past this build's limits checking it";
    assert_eq!(Err(vec![spent.to_owned()]), got, "{what}");
}

fn normalises(what: &str, text: &str) {
    let (s, a) = adhoc(&[], text).unwrap_or_else(|e| panic!("{what} does not check: {e:?}"));
    let p = check_schema(&s).expect("the schema checks");
    crate::norm::adhoc(&p, &a).unwrap_or_else(|e| panic!("{what} has no normal form: {e:?}"));
}

/// Returns the schema and the normal form of ad hoc `text`, asserting the normal form valid.
fn valid_normal_form(text: &str) -> (Committed, NormalAdhoc) {
    let (s, a) = adhoc(&[], text).unwrap_or_else(|e| panic!("{text} does not check: {e:?}"));
    let p = check_schema(&s).expect("the schema checks");
    let n = crate::norm::adhoc(&p, &a).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let got = crate::kernel::validate_normal(&s, n.terms(), &n.roots())
        .map_err(|e| e.reason().to_string());
    assert_eq!(Ok(()), got, "{text}");
    (s, n)
}

/// Returns each node of `terms` that `pick` maps to a pair of types, shown.
fn shown_types(
    s: &Schema,
    terms: &Terms,
    pick: impl Fn(&Kind, &Ty) -> Option<(Ty, Ty)>,
) -> Vec<(String, String)> {
    terms
        .iter()
        .filter_map(|n| pick(&n.kind, &n.ty))
        .map(|(a, b)| (s.show_ty(&a), s.show_ty(&b)))
        .collect()
}

#[test]
fn a_grouping_by_a_key_a_reduction_narrows_keeps_its_checked_type() {
    let (s, n) = valid_normal_form(
        "from e in identities.EmailPass, i in identities.(Google | Apple)
         group i by (if true then key i else key e) into g
         select { key: g.key, n: count(x for x in g) }",
    );
    let groups = shown_types(&s, n.terms(), |kind, ty| match (kind, ty) {
        (Kind::Group { by, .. }, Ty::Set(el)) => match el.as_ref() {
            Ty::Record(fs) => Some((n.terms().ty(*by).clone(), fs[0].1.clone())),
            _ => None,
        },
        _ => None,
    });
    let want = (
        "Key identities.(Google | Apple)".to_string(),
        "Key identities".to_string(),
    );
    assert_eq!(vec![want], groups);
}

#[test]
fn a_match_on_a_key_a_reduction_narrows_keeps_its_checked_type() {
    let (s, n) = valid_normal_form(
        "from e in identities.EmailPass, i in identities.(Google | Apple)
         select (match (if true then key i else key e)
                 | EmailPass x -> 1 | Google x -> 2 | Apple x -> 3)",
    );
    let derefs = shown_types(&s, n.terms(), |kind, ty| match kind {
        Kind::Deref { key, .. } => Some((n.terms().ty(*key).clone(), ty.clone())),
        _ => None,
    });
    let want = (
        "Key identities.(Google | Apple)".to_string(),
        "Identity".to_string(),
    );
    assert_eq!(vec![want], derefs);
}

#[test]
fn a_long_list_literal_parses_checks_and_normalises() {
    let rows = long_list(10_000, |i| format!("Raw {{ id: raws.key({i}), n: {i} }}"));
    normalises("rows", &format!("insert raws from {rows}"));
    let records = long_list(10_000, |i| format!("{{ n: {i}, m: {i} + 1 }}"));
    normalises("records", &format!("from r in {records} select r.n"));
}

/// Returns texts of every nesting form, each `n` levels deep.
fn nested_texts(n: usize) -> Vec<(&'static str, String)> {
    vec![
        (
            "parentheses",
            format!("{}1{}", "(".repeat(n), ")".repeat(n)),
        ),
        ("sets", format!("{}1{}", "[".repeat(n), "]".repeat(n))),
        ("a sum chain", vec!["1"; n].join(" + ")),
        ("negations", format!("{}true", "not ".repeat(n))),
        (
            "conditionals",
            format!("{}1", "if true then 1 else ".repeat(n)),
        ),
        (
            "records",
            format!("{}1{}", "{ a: ".repeat(n), " }".repeat(n)),
        ),
        (
            "generators",
            format!(
                "from {} select 1",
                (0..n)
                    .map(|i| format!("x{i} in raws"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        (
            "where clauses",
            format!("from r in raws {}select r.n", "where true ".repeat(n - 2)),
        ),
        (
            "a field chain",
            format!(
                "{}1{}{}",
                "{ a: ".repeat(n / 2),
                " }".repeat(n / 2),
                ".a".repeat(n / 2)
            ),
        ),
    ]
}

#[test]
fn nesting_past_the_limit_is_refused() {
    let n = crate::parse::MAX_DEPTH as usize + 1;
    for (form, text) in nested_texts(n) {
        let msg = match parse_adhoc(&text, Options::default()).ok() {
            Ok(_) => panic!("{form}: {n} levels parse"),
            Err(ds) => ds[0].message.clone(),
        };
        assert!(
            msg.starts_with("the text nests more than 64 levels deep"),
            "{form}: {msg}"
        );
    }
}

#[test]
fn nesting_within_the_limit_checks_and_normalises() {
    let n = crate::parse::MAX_DEPTH as usize - 2;
    for (form, text) in nested_texts(n) {
        normalises(form, &text);
    }
}

/// The associative operators, each with an operand of its type.
const ASSOCIATIVE: [(&str, &str); 3] = [("and", "true"), ("or", "true"), ("union", "[1]")];

/// Returns `n` copies of `operand` joined by `op`, inside `m` parentheses.
fn chain_in_parens(op: &str, operand: &str, n: usize, m: usize) -> String {
    format!(
        "{}{}{}",
        "(".repeat(m),
        vec![operand; n].join(&format!(" {op} ")),
        ")".repeat(m)
    )
}

/// Returns whether `text` parses, failing the test when it is refused for anything but its depth.
fn parses(text: &str) -> bool {
    match parse_adhoc(text, Options::default()).ok() {
        Ok(_) => true,
        Err(ds) => {
            let messages: Vec<String> = ds.into_iter().map(|d| d.message).collect();
            assert_eq!(
                vec!["the text nests more than 64 levels deep, found `)`"],
                messages
            );
            false
        }
    }
}

#[test]
fn associative_chains_count_the_height_of_a_balanced_tree() {
    for (op, operand) in ASSOCIATIVE {
        let limit = (0..)
            .take_while(|&m| parses(&chain_in_parens(op, operand, 2, m)))
            .last()
            .unwrap_or_else(|| panic!("{op}: a pair parses"));
        assert!(
            limit > 50,
            "{op}: a pair parses in only {limit} parentheses"
        );
        assert!(
            parses(&chain_in_parens(op, operand, 1024, limit - 9)),
            "{op}: 1024 terms are ten levels"
        );
        assert!(
            !parses(&chain_in_parens(op, operand, 1024, limit - 8)),
            "{op}: 1024 terms are more than nine levels"
        );
        assert!(
            parses(&chain_in_parens(op, operand, 1025, limit - 10)),
            "{op}: 1025 terms are eleven levels"
        );
        assert!(
            !parses(&chain_in_parens(op, operand, 1025, limit - 9)),
            "{op}: 1025 terms are more than ten levels"
        );
    }
}

#[test]
fn a_chain_past_the_limit_names_the_limit() {
    for (op, operand) in ASSOCIATIVE {
        let text = chain_in_parens(op, operand, 1 << 10, 60);
        let msg = match parse_adhoc(&text, Options::default()).ok() {
            Ok(_) => panic!("{op}: 70 levels parse"),
            Err(ds) => ds[0].message.clone(),
        };
        assert!(
            msg.starts_with("the text nests more than 64 levels deep"),
            "{op}: {msg}"
        );
    }
}

#[test]
fn a_thousand_term_filter_checks_and_normalises() {
    let terms = |op: &str, cmp: &str| {
        (0..1000)
            .map(|i| format!("r.n {cmp} {i}"))
            .collect::<Vec<_>>()
            .join(&format!(" {op} "))
    };
    let texts = [
        (
            "or",
            format!("from r in raws where {} select r", terms("or", "==")),
        ),
        (
            "and",
            format!("from r in raws where {} select r", terms("and", "!=")),
        ),
        (
            "union",
            (0..1000)
                .map(|i| format!("(from r in raws where r.n == {i} select r)"))
                .collect::<Vec<_>>()
                .join(" union "),
        ),
    ];
    on_small_stack(|| {
        for (op, text) in &texts {
            normalises(op, text);
        }
    });
}

#[test]
fn a_mixed_chain_keeps_precedence() {
    let (_, a) = adhoc(&[], "true or false and false").expect("checks");
    let (_, b) = adhoc(&[], "true or (false and false)").expect("checks");
    assert_eq!(
        format!("{:?}", a.terms.kind(a.items[0])),
        format!("{:?}", b.terms.kind(b.items[0]))
    );
}

#[test]
fn ten_thousand_transact_inserts_normalise_and_ten_thousand_lets_are_refused_past_the_limits() {
    let lets: String = (0..10_000)
        .map(|i| format!("  let u{i} = insert users {{ name: \"{i}\" }}\n"))
        .collect();
    let inserts: String = (0..10_000)
        .map(|i| format!("  insert users {{ name: \"{i}\" }}\n"))
        .collect();
    let (lets, inserts) = (format!("transact\n{lets}"), format!("transact\n{inserts}"));
    on_small_stack(|| {
        normalises("inserts", &inserts);
        past_the_limits("lets", &lets);
    });
}

#[test]
fn two_thousand_match_arms_are_refused_past_the_limits() {
    let arms: String = (0..2000).map(|i| format!(" | {i} -> {i}")).collect();
    let write_arms: String = (0..2000)
        .map(|i| format!(" | {i} -> insert users {{ name: \"{i}\" }}"))
        .collect();
    let query = format!("from r in raws select match r.n{arms} | _ -> 0");
    let write = format!("transact let n = 1 match n{write_arms} | _ -> skip");
    on_small_stack(|| {
        past_the_spend("a query match", &query);
        past_the_limits("a write match", &write);
    });
}

#[test]
fn four_thousand_match_arms_and_alternatives_are_refused_past_the_limits() {
    let arms = |arm: &dyn Fn(usize) -> String| -> String { (0..4000).map(arm).collect() };
    let alts: Vec<String> = (0..4000).map(|i| i.to_string()).collect();
    type Refused = fn(&str, &str);
    let texts: [(&str, String, Refused); 3] = [
        (
            "literal arms",
            format!(
                "from r in raws select match r.n{} | _ -> 0",
                arms(&|i| format!(" | {i} -> {i}"))
            ),
            past_the_spend,
        ),
        (
            "guarded arms",
            format!(
                "from r in raws select match r.n{} | _ -> 0",
                arms(&|i| format!(" | x if x == {i} -> {i}"))
            ),
            past_the_limits,
        ),
        (
            "guarded literal arms",
            format!(
                "from r in raws select match r.n{} | _ -> 0",
                arms(&|i| format!(" | {i} if r.id == raws.key({i}) -> {i}"))
            ),
            past_the_limits,
        ),
    ];
    let alternatives = format!(
        "from r in raws select match r.n | {} -> 1 | _ -> 0",
        alts.join(" | ")
    );
    on_small_stack(|| {
        for (what, text, refused) in &texts {
            refused(what, text);
        }
        past_the_spend("alternatives", &alternatives);
    });
}

/// Returns the checked and the normalised ad hoc `text` over parameters `n: I64` and `m: I64`.
fn checked_and_normal(text: &str) -> (Adhoc, NormalAdhoc) {
    let (s, a) = adhoc(&[("n", "I64"), ("m", "I64")], text)
        .unwrap_or_else(|e| panic!("{text}\ndoes not check: {e:?}"));
    let p = check_schema(&s).expect("the schema checks");
    let n =
        crate::norm::adhoc(&p, &a).unwrap_or_else(|e| panic!("{text}\nhas no normal form: {e:?}"));
    (a, n)
}

/// Returns the number of distinct terms under `t`.
fn distinct(terms: &Terms, t: Tm) -> usize {
    let mut seen = BTreeSet::new();
    let mut stack = vec![t];
    while let Some(s) = stack.pop() {
        if seen.insert(s) {
            stack.extend(terms.children(s));
        }
    }
    seen.len()
}

/// Returns the size of `t` as a tree, or `cap` when it is at least `cap`.
fn tree_size(terms: &Terms, t: Tm, cap: usize) -> usize {
    let mut size = 0;
    let mut stack = vec![t];
    while let Some(s) = stack.pop() {
        size += 1;
        if size == cap {
            break;
        }
        stack.extend(terms.children(s));
    }
    size
}

/// Returns match texts of `n` arms that each test more than once: guarded literal arms of a
/// query and of a write, two field literals, and a nested constructor with a guard.
fn multi_test_matches(n: usize) -> Vec<(&'static str, String)> {
    let arms = |arm: &dyn Fn(usize) -> String| -> String { (0..n).map(arm).collect() };
    vec![
        (
            "guarded literals",
            format!(
                "match n{} | _ -> 0",
                arms(&|i| format!(" | {i} if m > {i} -> {i}"))
            ),
        ),
        (
            "guarded write",
            format!(
                "transact match n{} | _ -> skip",
                arms(&|i| format!(" | {i} if m > {i} -> insert users {{ name: \"{i}\" }}"))
            ),
        ),
        (
            "two field literals",
            format!(
                "from o in orders select match o{} | _ -> 0",
                arms(&|i| format!(" | Order {{ total: {i}, qty: {i} }} -> {i}"))
            ),
        ),
        (
            "nested constructor",
            format!(
                "from v in invoices select match v{} | _ -> 0",
                arms(&|i| format!(" | Invoice {{ status: Draft }} if m > {i} -> {i}"))
            ),
        ),
    ]
}

#[test]
fn match_kernel_terms_grow_linearly_in_multi_test_arms() {
    const CAP: usize = 1 << 20;
    let small = multi_test_matches(12);
    let large = multi_test_matches(24);
    for ((what, s), (_, l)) in small.iter().zip(&large) {
        let (sa, sn) = checked_and_normal(s);
        let (la, ln) = checked_and_normal(l);
        let checked = (
            tree_size(&sa.terms, sa.items[0], CAP),
            tree_size(&la.terms, la.items[0], CAP),
        );
        let normal = (
            distinct(sn.terms(), sn.items()[0]),
            distinct(ln.terms(), ln.items()[0]),
        );
        assert!(
            checked.1 < 3 * checked.0,
            "{what}: the checked tree grows from {} to {} terms",
            checked.0,
            checked.1
        );
        assert!(
            normal.1 < 3 * normal.0,
            "{what}: the normal form grows from {} to {} distinct terms",
            normal.0,
            normal.1
        );
    }
}

/// Returns how long `f` takes.
#[test]
fn a_guarded_write_match_of_64_arms_is_refused_past_the_limits() {
    past_the_limits("guarded write", &multi_test_matches(64)[1].1);
}

#[test]
fn a_query_match_of_64_two_literal_arms_is_refused_past_the_limits() {
    past_the_limits("two field literals", &multi_test_matches(64)[2].1);
}

#[test]
fn a_chain_of_nested_chains_counts_its_height() {
    let mut e = "1".to_string();
    for _ in 0..2 {
        e = format!("({e}{})", " + 1".repeat(40));
    }
    let msg = match parse_adhoc(&e, Options::default()).ok() {
        Ok(_) => panic!("{e} parses"),
        Err(ds) => ds[0].message.clone(),
    };
    assert!(msg.starts_with("the text nests more than"), "{msg}");
}

#[test]
fn nested_parenthesised_writes_parse_in_linear_attempts() {
    let n = 18;
    let text = format!(
        "{}true{}",
        "(if ".repeat(n),
        " then 1 else 2) == 1".repeat(n)
    );
    let items = parse_adhoc(&text, Options::default())
        .ok()
        .unwrap_or_else(|ds| panic!("{ds:?}"));
    let [ast::AdhocItem::Expr(e)] = items.as_slice() else {
        panic!("not one expression: {items:?}");
    };
    assert_eq!(Span::new(0, text.len()), e.span);
}

const LOGINS: &str = r"
type Login { id: Key logins, user: Key users }
  = Password { email: Text }
  | Sso      { issuer: Text, subject: Text }
  | Passkey  { credential: Bytes }
relation logins : Login
  key id generate sequence
  unique (lower(email)) in Password
  index (user) in (Sso | Passkey)
  index (issuer, subject) in Sso
  index (user)
set Federated of logins = Sso | Passkey

type Settled = Open | Paid { receipt: Text }
type Bill = { id: Key bills, state: Settled }
relation bills : Bill key id generate sequence unique (state.Paid.receipt)
";

fn reindexed(text: &str) -> Result<Option<usize>, Vec<String>> {
    let a = adhoc_over(LOGINS, text)?;
    match a.commands.as_slice() {
        [
            AdhocCommand {
                command: Command::Reindex { index, .. },
                ..
            },
        ] => Ok(*index),
        cs => panic!("{text}\nis not one reindex: {cs:?}"),
    }
}

fn reindexes(text: &str, index: usize) {
    match reindexed(text) {
        Ok(found) => assert_eq!(Some(index), found, "{text}"),
        Err(errs) => panic!("{text}\nrefused: {errs:?}"),
    }
}

#[test]
fn reindex_names_a_declared_index_by_its_clause() {
    reindexes("reindex logins index (lower(email)) in Password", 0);
    reindexes("reindex logins index (user) in (Sso | Passkey)", 1);
    reindexes("reindex logins index (issuer, subject) in Sso", 2);
    reindexes(
        "reindex logins index (user) in (Password | Sso | Passkey)",
        3,
    );
    reindexes("reindex bills index (state.Paid.receipt) in Bill", 0);
}

#[test]
fn reindex_matches_the_clause_however_it_is_spaced_or_grouped() {
    reindexes("reindex logins index ( lower( email ) ) in Password", 0);
    reindexes("reindex logins index ((user)) in (Passkey | Sso)", 1);
    reindexes("reindex logins index (user) in Federated", 1);
    reindexes(
        "reindex logins\n  index (issuer,subject)\n  in Sso offline",
        2,
    );
}

#[test]
fn reindex_with_no_in_names_the_one_index_of_those_fields() {
    reindexes("reindex logins index (lower(email))", 0);
    reindexes("reindex logins index (issuer, subject)", 2);
    reindexes("reindex bills index (state.Paid.receipt)", 0);
}

#[test]
fn reindex_without_a_clause_rebuilds_every_index() {
    let a = adhoc_over(LOGINS, "reindex logins").expect("checks");
    let [AdhocCommand { command, .. }] = a.commands.as_slice() else {
        panic!("one command: {:?}", a.commands);
    };
    let s = schema(LOGINS).expect("the schema builds");
    let logins = rel_id(&s, "logins");
    assert_eq!(
        &Command::Reindex {
            relation: logins,
            index: None,
            online: true,
        },
        command
    );
}

#[test]
fn reindex_is_online_unless_offline_is_written() {
    let online = |text: &str| match adhoc_over(LOGINS, text)
        .expect("checks")
        .commands
        .as_slice()
    {
        [
            AdhocCommand {
                command: Command::Reindex { online, .. },
                ..
            },
        ] => *online,
        cs => panic!("{text}\nis not one reindex: {cs:?}"),
    };
    assert!(online("reindex logins index (user) in Federated"));
    assert!(online("reindex logins online"));
    assert!(!online("reindex logins index (user) in Federated offline"));
}

const LOGIN_KEY: RegisteredQuery = ("web", "2.4", "login_key", &["Key users"]);

fn explained(params: &[(&str, &str)], text: &str) -> (Adhoc, Explained) {
    match adhoc_in(&[LOGIN_KEY], params, text) {
        Ok((_, a)) => match a.commands.as_slice() {
            [
                AdhocCommand {
                    command: Command::Explain { target, .. },
                    ..
                },
            ] => {
                let target = target.clone();
                (a, target)
            }
            cs => panic!("{text}\nis not one explain: {cs:?}"),
        },
        Err(errs) => panic!("{text}\nrefused: {errs:?}"),
    }
}

fn explain_refused(bundles: &[RegisteredQuery], text: &str, refusals: &[&str]) {
    match adhoc_in(bundles, &[], text) {
        Ok(_) => panic!("{text}\naccepted; expected the refusals {refusals:?}"),
        Err(errs) => assert_eq!(refusals, errs, "{text}"),
    }
}

#[test]
fn explain_of_a_registered_call_checks_against_its_bundle() {
    let (a, target) = explained(&[], "explain analyze web-2.4::login_key(users.key(3))");
    let Explained::Registered {
        bundle,
        query,
        args,
        ..
    } = target
    else {
        panic!("a registered call: {target:?}");
    };
    assert_eq!(
        ("web", "2.4"),
        (bundle.family.as_str(), bundle.version.as_str())
    );
    assert_eq!("login_key", query);
    let [arg] = args.as_slice() else {
        panic!("one argument: {args:?}");
    };
    assert!(matches!(a.terms.ty(*arg), Ty::Key { .. }));
    assert!(a.items.is_empty());
    explained(&[("u", "Key users")], "explain web-2.4::login_key(u)");
}

#[test]
fn explain_of_a_call_of_an_unknown_bundle_is_refused() {
    explain_refused(
        &[],
        "explain web-2.4::login_key(users.key(3))",
        &["bundle `web-2.4` is not registered"],
    );
    explain_refused(
        &[LOGIN_KEY],
        "explain web-2.5::login_key(users.key(3))",
        &["bundle `web-2.5` is not registered"],
    );
    explain_refused(
        &[LOGIN_KEY],
        "explain web-2.4::logout(users.key(3))",
        &["bundle `web-2.4` registers no query `logout`"],
    );
}

#[test]
fn explain_of_a_registered_call_checks_its_arguments() {
    explain_refused(
        &[LOGIN_KEY],
        "explain web-2.4::login_key(3)",
        &["expected Key users, found I64"],
    );
    explain_refused(
        &[LOGIN_KEY],
        "explain web-2.4::login_key(users.key(3), 4)",
        &["`web-2.4::login_key` takes 1 argument, given 2"],
    );
    explain_refused(
        &[LOGIN_KEY],
        "explain web-2.4::login_key()",
        &["`web-2.4::login_key` takes 1 argument, given 0"],
    );
    explain_refused(
        &[LOGIN_KEY],
        "explain web-2.4::login_key(nosuch)",
        &["`nosuch` is a parameter of this text, but the call supplies no value for it"],
    );
}

#[test]
fn explain_keeps_the_term_its_statement_would_have() {
    for text in [
        "from u in users select u.name",
        "insert users { name: \"a\" }",
        "transact insert users { name: \"a\" }",
    ] {
        let (_, statement) = adhoc(&[], text).expect("checks");
        let (a, target) = explained(&[], &format!("explain {text}"));
        let Explained::Statement(t) = target else {
            panic!("{text}\nis not a statement: {target:?}");
        };
        assert_eq!(
            statement.terms.ty(statement.items[0]),
            a.terms.ty(t),
            "{text}"
        );
        assert!(a.items.is_empty(), "{text}");
    }
}

fn command_of(params: &[(&str, &str)], text: &str) -> (Committed, Adhoc, Command) {
    let (s, a) = adhoc(params, text).unwrap_or_else(|e| panic!("{text}\nrefused: {e:?}"));
    let [AdhocCommand { command, .. }] = a.commands.as_slice() else {
        panic!("{text}\nis not one command: {:?}", a.commands);
    };
    let command = command.clone();
    (s, a, command)
}

#[test]
fn every_command_keeps_the_terms_of_its_expressions() {
    type Case<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a str);
    let cases: &[Case] = &[
        (
            &[],
            "pin plan catalog::plans.key(8812)",
            "Key catalog::plans",
        ),
        (
            &[("p", "Key catalog::plans")],
            "unpin plan p",
            "Key catalog::plans",
        ),
        (&[], "cancel call sys::calls.key(812)", "Key sys::calls"),
        (
            &[("s", "Key sys::sessions")],
            "terminate session s",
            "Key sys::sessions",
        ),
        (
            &[],
            "set setting VacuumBudget = { io: 0.2, cpu: 0.5 }",
            "{ cpu: F64, io: F64 }",
        ),
        (
            &[],
            "export (from i in identities.Google select i) to \"google.parquet\"",
            "Set Identity.Google",
        ),
        (
            &[],
            "archive audit through 991204 to \"audit.arrow\"",
            "I64",
        ),
        (&[("k", "Text")], "dump to \"d\" encrypt k", "Text"),
        (
            &[("k", "Text")],
            "restore from \"d\" to \"f\" decrypt k",
            "Text",
        ),
        (
            &[("t", "Instant")],
            "restore from \"d\" to \"f\" at instant t",
            "Instant",
        ),
        (
            &[("p", "Position")],
            "restore from \"d\" to \"f\" at position p",
            "Position",
        ),
        (&[], "explain from u in users select u.name", "Set Text"),
    ];
    for (params, text, ty) in cases {
        let (s, a, command) = command_of(params, text);
        let terms = command.terms();
        let [t] = terms.as_slice() else {
            panic!("{text}\nhas not one term: {terms:?}");
        };
        assert_eq!(*ty, s.show_ty(a.terms.ty(*t)), "{text}");
        assert!(a.items.is_empty(), "{text}");
    }
}

#[test]
#[expect(clippy::cognitive_complexity, reason = "split it below the threshold")]
fn commands_with_no_expression_keep_what_they_name() {
    let (s, _, c) = command_of(&[], "vacuum users");
    assert_eq!(Command::Vacuum(rel_id(&s, "users")), c);
    let (s, _, c) = command_of(&[], "verify identities");
    assert_eq!(Command::Verify(Some(rel_id(&s, "identities"))), c);
    assert_eq!(Command::Verify(None), command_of(&[], "verify").2);
    assert_eq!(
        Command::Compact("new.adt".into()),
        command_of(&[], r#"compact into "new.adt""#).2
    );
    assert_eq!(
        Command::FinalizeUpgrade,
        command_of(&[], "finalize upgrade").2
    );
    assert_eq!(Command::PrintSchema, command_of(&[], "print schema").2);
    assert_eq!(Command::RotateDek, command_of(&[], "rotate key dek").2);
    assert_eq!(
        Command::RotateKek("kms://k".into()),
        command_of(&[], "rotate key kek \"kms://k\"").2
    );
    assert_eq!(
        Command::DestroyDek(3),
        command_of(&[], "destroy key dek 3").2
    );
    assert_eq!(
        Command::Backup {
            path: "b".into(),
            incremental: true
        },
        command_of(&[], "backup to \"b\" incremental").2
    );
    assert_eq!(
        Command::RegisterBundle("web-2.4.adt".into()),
        command_of(&[], "register bundle \"web-2.4.adt\"").2
    );
    assert_eq!(
        Command::ApplyMigrations(vec!["0013.adt".into(), "0014.adt".into()]),
        command_of(&[], "apply migrations \"0013.adt\" \"0014.adt\"").2
    );
    assert!(matches!(
        command_of(&[], "retire bundle web-2.4").2,
        Command::RetireBundle(b) if b.family == "web" && b.version == "2.4"
    ));
    assert!(matches!(
        command_of(&[], "supersede bundle web-2.3 by web-2.4").2,
        Command::SupersedeBundle(a, b) if a.version == "2.3" && b.version == "2.4"
    ));
    assert_eq!(
        Command::Restore {
            from: "d".into(),
            to: "f".into(),
            decrypt: None,
            point: Some(RestorePoint::BeforeVersion(12)),
        },
        command_of(&[], "restore from \"d\" to \"f\" before version 12").2
    );
    assert_eq!(
        Command::Dump {
            path: "d".into(),
            encrypt: None
        },
        command_of(&[], "dump to \"d\"").2
    );
    assert!(matches!(
        command_of(&[], "set setting StatementLimit = { limit: None }").2,
        Command::SetSetting { .. }
    ));
}

#[test]
fn commands_keep_their_place_among_the_statements() {
    let (_, a) = adhoc(
        &[],
        "compact into \"c.adt\"\nfrom u in users select u.name\nvacuum users\nexplain from p in posts select p\nfrom p in posts select p.title\nprint schema",
    )
    .expect("checks");
    assert_eq!(2, a.items.len());
    let places: Vec<usize> = a.commands.iter().map(|c| c.at).collect();
    assert_eq!(vec![0, 1, 1, 2], places);
}

#[test]
fn command_terms_normalise_with_the_statements() {
    let (s, a) = adhoc_in(
        &[LOGIN_KEY],
        &[("u", "Key users")],
        "from x in users select x.name
export (from i in identities where i.user == u select display_name(i)) to \"x\"
explain web-2.4::login_key(u)",
    )
    .expect("checks");
    let program = check_schema(&s).expect("the schema checks");
    let n = crate::norm::adhoc(&program, &a).expect("normalises");
    assert_eq!(1, n.items().len());
    assert_eq!(2, n.commands().len());
    for (c, d) in a.commands.iter().zip(n.commands()) {
        assert_eq!(c.at, d.at);
        assert_eq!(c.command.terms().len(), d.command.terms().len());
        for (t, u) in c.command.terms().into_iter().zip(d.command.terms()) {
            assert_eq!(a.terms.ty(t), n.terms().ty(u));
        }
    }
    let Command::Export { source, .. } = n.commands()[0].command else {
        panic!("an export: {:?}", n.commands()[0]);
    };
    assert!(
        !n.terms().any(source, |k| matches!(k, Kind::Call { .. })),
        "a normal export source inlines its calls"
    );
}

#[test]
fn a_passphrase_written_in_the_text_is_refused() {
    let reason = "the passphrase is a parameter of the text, never written in it";
    for (params, text) in [
        (&[][..], "dump to \"d\" encrypt \"k\""),
        (&[], "dump to \"d\" encrypt k"),
        (&[], "restore from \"d\" to \"f\" decrypt users"),
        (&[], "restore from \"d\" to \"f\" decrypt \"k\""),
        (&[("k", "Text")], "dump to \"d\" encrypt (k ++ \"x\")"),
        (
            &[("k", "Text")],
            "restore from \"d\" to \"f\" decrypt (k ++ \"x\")",
        ),
    ] {
        let errs = adhoc(params, text).expect_err(text);
        assert_eq!(vec![reason.to_owned()], errs, "{text}");
    }
}

/// Contract: a text whose spend runs out while it is checked or normalised is refused, whichever
/// charge ran out. Searches every allowance up to the first the text compiles within.
#[test]
fn a_text_is_refused_at_every_allowance_its_check_runs_out_in() {
    let s = schema("").expect("the running schema builds");
    let program = check_schema(&s).expect("the schema checks");
    let text = "from r in raws select match r.n | 1 -> [r.n] | _ -> []";
    let items = parse_adhoc(text, Options::default()).ok().expect("parsed");
    let spent = |pass: &str| vec![format!("the text spends past this build's limits {pass}")];
    let mut refused = 0;
    for left in 0.. {
        let _spend = crate::limit::Spend::of(left);
        let got = check_adhoc(&program, &items, &BTreeMap::new());
        let ran_out = crate::limit::charge(crate::limit::Pass::Check, 0).is_err();
        match got {
            Err(ds) => {
                let got: Vec<String> = ds.into_iter().map(|d| d.message).collect();
                let checking = got == spent("checking it");
                assert!(
                    checking || got == spent("normalising it"),
                    "at {left}: {got:?}"
                );
                refused += usize::from(checking);
            }
            Ok(_) => {
                assert!(!ran_out, "checked past its spend at {left}");
                break;
            }
        }
    }
    assert!(refused > 0, "no allowance was refused checking it");
}

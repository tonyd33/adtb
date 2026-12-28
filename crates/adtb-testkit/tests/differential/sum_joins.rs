//! Every form that joins two values, over values whose anonymous sums stand in fields, sets and
//! type arguments: the result's type holds each sum's every constructor, and the engine returns
//! the reference's rows. A pattern covers the whole sum in every place, whichever side of it the
//! join stands.

use std::collections::BTreeMap;

use adtb_lang::parse::{Options, parse_adhoc};
use adtb_testkit::cases::Case;

use super::{Got, adhoc_checked, engine_eval, profile, reference_eval, with_case};

const SCHEMA: &str = "module app
type Item = { id: Key items, qty: I64 }
relation items : Item key id generate sequence
fn shape (n: I64) -> Q | P { n: I64 } = if n > 0 then P { n: n } else Q
fn deep (n: I64) -> A { x: P { n: I64 } | Q } | B = if n > 0 then A { x: P { n: n } } else B
fn two [a] (x: a, y: a) -> a = y
fn held [a] (x: a) -> { h: a } = { h: x }
fn pair [a] (p: { x: a, y: a }) -> a = p.x
fn applied (f: I64 -> I64) -> I64 = f(1)
";

const MIGRATION: &str = "module app
add module app
add type Item = { id: Key items, qty: I64 }
add relation items : Item key id generate sequence
define fn shape (n: I64) -> Q | P { n: I64 } = if n > 0 then P { n: n } else Q
define fn deep (n: I64) -> A { x: P { n: I64 } | Q } | B = if n > 0 then A { x: P { n: n } } else B
define fn two [a] (x: a, y: a) -> a = y
define fn held [a] (x: a) -> { h: a } = { h: x }
define fn pair [a] (p: { x: a, y: a }) -> a = p.x
define fn applied (f: I64 -> I64) -> I64 = f(1)
";

/// Two values to join, and the sum that holds the constructors of both, its constructors in name
/// order.
struct Pair {
    name: &'static str,
    values: [&'static str; 2],
    sum: &'static str,
}

const PAIRS: [Pair; 5] = [
    Pair {
        name: "both inferred",
        values: ["Zed", "Ann { m: 1 }"],
        sum: "Ann { m: I64 } | Zed",
    },
    Pair {
        name: "one inferred, one declared",
        values: ["P { n: 7 }", "shape(0)"],
        sum: "P { n: I64 } | Q",
    },
    Pair {
        name: "inferred within inferred",
        values: ["C { v: Zed }", "C { v: Ann { m: 1 } }"],
        sum: "C { v: Ann { m: I64 } | Zed }",
    },
    Pair {
        name: "a record within inferred",
        values: ["C { v: { w: Zed } }", "D { v: 1 }"],
        sum: "C { v: { w: Zed } } | D { v: I64 }",
    },
    Pair {
        name: "inferred within declared",
        values: ["A { x: Q }", "deep(3)"],
        sum: "A { x: P { n: I64 } | Q } | B",
    },
];

/// A value or type with a place for another, written `@`; a type gives `atom` in place of `@`
/// where the notation takes a type argument.
struct Shape {
    value: &'static str,
    ty: &'static str,
    atom: bool,
}

const fn shape(value: &'static str, ty: &'static str, atom: bool) -> Shape {
    Shape { value, ty, atom }
}

/// What a joined value stands in.
const HOLDERS: [Shape; 7] = [
    shape("@", "@", false),
    shape("{ b: @ }", "{ b: @ }", false),
    shape("[@]", "Set @", true),
    shape("Some { value: @ }", "Option.Some @", true),
    shape("H { v: @ }", "H { v: @ }", false),
    shape(
        "{ a: shape(1), b: @ }",
        "{ a: P { n: I64 } | Q, b: @ }",
        false,
    ),
    shape("{ b: @, c: Yes }", "{ b: @, c: Yes }", false),
];

/// The forms that join `L` and `R`, with the type of the result, `@` that of their join.
const FORMS: [(&str, &str); 20] = [
    ("[L, R]", "Set @"),
    ("[L, R, L]", "Set @"),
    ("[L] union [R]", "Set @"),
    ("[L] union ([R] union [L])", "Set @"),
    ("from i in items select if i.qty > 1 then L else R", "Set @"),
    (
        "from i in items select match i.qty | 1 -> L | _ -> R",
        "Set @",
    ),
    ("fix s = [L] union (from x in s select R) in s", "Set @"),
    ("fix s = [L] union t, t = [R] union s in t", "Set @"),
    ("two(L, R)", "@"),
    ("[two(L, L), two(R, R)]", "Set @"),
    ("pair({ x: L, y: R })", "@"),
    ("[held(L), held(R)]", "Set { h: @ }"),
    ("L == R", "Bool"),
    ("[{ e: L }] == [{ e: R }]", "Bool"),
    ("from l in [L], r in [R] from z in [l, r] select z", "Set @"),
    (
        "from l in [L], i in items select if i.qty > 1 then l else R",
        "Set @",
    ),
    (
        "from l in [L], i in items \
         select match (if i.qty > 1 then Some { value: l } else None) \
         | Some { value } -> value | None -> R",
        "Set @",
    ),
    (
        "from v in [F { y: L }, G { y: R }] select match v | F { y } | G { y } -> y",
        "Set @",
    ),
    (
        "from l in [L] select { one: [l, R], two: [R, l] }",
        "Set { one: Set @, two: Set @ }",
    ),
    (
        "(from l in [{ k: L }] group l by l.k into g select g.key) \
         union (from r in [{ k: R }] group r by r.k into g select g.key)",
        "Set @",
    ),
];

/// Returns type `ty` where the notation takes one type argument.
fn atom(ty: &str) -> String {
    if ty.starts_with('{') {
        ty.to_owned()
    } else {
        format!("({ty})")
    }
}

/// Returns `outer` holding `ty` at its place.
fn held_type(outer: &Shape, ty: &str) -> String {
    let inner = if outer.atom { atom(ty) } else { ty.to_owned() };
    outer.ty.replace('@', &inner)
}

/// Returns the type a form of type `form` gives a join of type `ty`.
fn form_type(form: &str, ty: &str) -> String {
    form.replace("Set @", &format!("Set {}", atom(ty)))
        .replace('@', ty)
}

/// One text of the search, with what it covers and the type the rule gives it.
struct Joined {
    covers: [String; 3],
    text: String,
    ty: String,
}

/// One text in this many runs by default, of those whose values stand in at most one holder. It
/// shares no factor with the number of forms, pairs or holders, so the sample meets each.
const STRIDE: usize = 3;

/// Returns every text of the search whose values stand in at most `depth` holders.
fn texts(depth: usize) -> Vec<Joined> {
    let mut holders: Vec<(String, Vec<&Shape>)> = Vec::new();
    for outer in &HOLDERS {
        holders.push((outer.value.to_owned(), vec![outer]));
        for inner in HOLDERS[1..]
            .iter()
            .filter(|_| depth > 1 && outer.value != "@")
        {
            holders.push((outer.value.replace('@', inner.value), vec![outer, inner]));
        }
    }
    let mut out = Vec::new();
    for (value, shapes) in &holders {
        for pair in &PAIRS {
            let ty = (shapes.iter().rev()).fold(pair.sum.to_owned(), |t, s| held_type(s, &t));
            for swapped in [false, true] {
                let [l, r] = pair.values.map(|v| value.replace('@', v));
                let (l, r) = if swapped { (r, l) } else { (l, r) };
                for (form, form_ty) in FORMS {
                    let text = form.replace('L', "\u{1}").replace('R', "\u{2}");
                    out.push(Joined {
                        covers: [value.clone(), pair.name.to_owned(), form.to_owned()],
                        text: text.replace('\u{1}', &l).replace('\u{2}', &r),
                        ty: form_type(form_ty, &ty),
                    });
                }
            }
        }
    }
    out
}

/// A match on `r.b` that names each constructor of its sum, and one that omits the constructor only
/// `JOIN` adds to it.
const MATCHES: [&str; 2] = [
    "(match r.b | Point -> 1 | Line { w } -> w)",
    "(match r.b | Point -> 1)",
];

/// A join that adds `Line` to the sum of `r.b`, and its type.
const JOIN: [&str; 2] = [
    "[r, { b: Line { w: 2 } }]",
    "Set { b: Line { w: I64 } | Point }",
];

/// What the statement selects over `r`, its match written `M` and the join `J`, with the type of
/// what it selects.
const PLACES: [(&str, &str); 20] = [
    ("select { l: J, n: M }", "{ l: J, n: I64 }"),
    ("select { n: M, l: J }", "{ l: J, n: I64 }"),
    ("select { n: M + 1, l: J }", "{ l: J, n: I64 }"),
    ("select { n: [2, M], l: J }", "{ l: J, n: Set I64 }"),
    (
        "select { n: Some { value: M }, l: J }",
        "{ l: J, n: Option.Some I64 }",
    ),
    (
        "select { n: C { v: M }, l: J }",
        "{ l: J, n: C { v: I64 } }",
    ),
    ("select { n: two(M, 3), l: J }", "{ l: J, n: I64 }"),
    (
        "select { n: applied(fn x -> x + M), l: J }",
        "{ l: J, n: I64 }",
    ),
    (
        "select { n: sum(x + M for x in [1]), l: J }",
        "{ l: J, n: I64 }",
    ),
    (
        "select { n: exists x in [1] where x == M, l: J }",
        "{ l: J, n: Bool }",
    ),
    (
        "select { n: match M | 1 -> 2 | n -> n, l: J }",
        "{ l: J, n: I64 }",
    ),
    (
        "select { n: match 1 | 1 -> M | n -> n, l: J }",
        "{ l: J, n: I64 }",
    ),
    (
        "select { n: { r with b: Line { w: M } }, l: J }",
        "{ l: J, n: { b: Line { w: I64 } | Point } }",
    ),
    (
        "select { n: (from x in [1] from y in [M] select x + y), l: J }",
        "{ l: J, n: Set I64 }",
    ),
    (
        "select { n: fix s = [M] union (from x in s where x < 0 select x) in s, l: J }",
        "{ l: J, n: Set I64 }",
    ),
    ("select if M == 1 then J else [r]", "J"),
    ("where M == 1 select J", "J"),
    ("from n in [M] select { n: n, l: J }", "{ l: J, n: I64 }"),
    ("from l in [J] select { n: M, l: l }", "{ l: J, n: I64 }"),
    ("from l in [J] where M == 1 select { l: l }", "{ l: J }"),
];

#[test]
fn a_pattern_covers_the_whole_sum_in_every_place_before_and_after_the_join() {
    let case = Case::of_text(
        SCHEMA.to_owned(),
        MIGRATION.to_owned(),
        Vec::new(),
        Vec::new(),
    );
    let source = adtb_lang::signature::replay([MIGRATION]).expect("the migration replays");
    let compiled = source.check().expect("the schema checks");
    let compiled = compiled.commit().expect("the schema settles");
    let [join, joined] = JOIN;
    let [every, omitting] = MATCHES;
    with_case(0, &case, |env| {
        for (place, ty) in PLACES {
            let of = |m: &str| {
                let selected = place.replace('M', m).replace('J', join);
                format!("from r in [{{ b: Point }}] {selected}")
            };
            let checked = |text: &str| {
                let items = parse_adhoc(text, Options::default()).ok();
                let items = items.unwrap_or_else(|ds| panic!("`{text}` does not parse: {ds:?}"));
                adtb_lang::check::check_adhoc(&compiled, &items, &BTreeMap::new())
                    .map(|a| compiled.schema().show_ty(a.terms().ty(a.items()[0])))
                    .map_err(|ds| ds.into_iter().map(|d| d.message).collect::<Vec<_>>())
            };
            let text = of(every);
            let want = format!("Set {}", atom(&ty.replace('J', joined)));
            assert_eq!(checked(&text), Ok(want), "`{text}`");
            let (got, want) = (engine_eval(env.db, &text), reference_eval(env.fx, &text));
            assert!(
                matches!(&want, Got::Rows(rows) if !rows.is_empty()) && got.agrees(&want, 0.0),
                "`{text}` gives {got:?}, the reference {want:?}"
            );
            let text = of(omitting);
            let refused = vec!["match does not cover `Line _`".to_owned()];
            assert_eq!(checked(&text), Err(refused), "`{text}`");
        }
    })
    .unwrap_or_else(|why| panic!("{why}"));
}

#[test]
fn each_form_that_joins_two_sums_gives_one_holding_every_constructor_of_both() {
    let texts: Vec<Joined> = if profile::every_case() {
        texts(2)
    } else {
        texts(1).into_iter().step_by(STRIDE).collect()
    };
    let case = Case::of_text(
        SCHEMA.to_owned(),
        MIGRATION.to_owned(),
        vec!["insert items from (from q in [1, 2] select { qty: q })".to_owned()],
        Vec::new(),
    );
    let source = adtb_lang::signature::replay([MIGRATION]).expect("the migration replays");
    let compiled = source.check().expect("the schema checks");
    let compiled = compiled.commit().expect("the schema settles");
    let mut found = Vec::new();
    let mut agreed: BTreeMap<&str, usize> = BTreeMap::new();
    with_case(0, &case, |env| {
        for j in &texts {
            let (text, want) = (&j.text, &j.ty);
            let items = parse_adhoc(text, Options::default()).ok();
            let items = items.unwrap_or_else(|ds| panic!("`{text}` does not parse: {ds:?}"));
            let ty = match adhoc_checked(&compiled, text, &items) {
                Ok(Some(adhoc)) => {
                    let ty = adhoc.terms().ty(adhoc.items()[0]);
                    compiled.schema().show_ty(ty)
                }
                Ok(None) => "none, the text refused".to_owned(),
                Err(why) => why,
            };
            if ty != *want {
                found.push(format!("`{text}` has type {ty}, not {want}"));
                continue;
            }
            let (got, want) = (engine_eval(env.db, text), reference_eval(env.fx, text));
            let rows = |g: &Got| matches!(g, Got::Rows(rows) if !rows.is_empty());
            if !rows(&want) || !got.agrees(&want, 0.0) {
                found.push(format!("`{text}` gives {got:?}, the reference {want:?}"));
                continue;
            }
            for covered in &j.covers {
                *agreed.entry(covered).or_default() += 1;
            }
        }
    })
    .unwrap_or_else(|why| panic!("{why}"));
    let shown = found.len().min(12);
    assert!(
        found.is_empty(),
        "{} of {} texts:\n{}",
        found.len(),
        texts.len(),
        found[..shown].join("\n")
    );
    let floor = |covered: &str, others: usize| {
        let n = agreed.get(covered).copied().unwrap_or(0);
        assert!(n >= others / STRIDE, "`{covered}` agrees on {n} texts");
    };
    for (form, _) in FORMS {
        floor(form, 2 * HOLDERS.len() * PAIRS.len());
    }
    for pair in &PAIRS {
        floor(pair.name, 2 * HOLDERS.len() * FORMS.len());
    }
    for holder in &HOLDERS {
        floor(holder.value, 2 * PAIRS.len() * FORMS.len());
    }
}

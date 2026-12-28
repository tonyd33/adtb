use super::*;
use crate::check::check_schema;
use crate::sampled::{ALONE, EXTENDED, checking_every_hit};
use adtb_testkit::Rng;
use adtb_testkit::profile::{assert_reached, deep};

/// The operators of one drawn migration, and the migrations drawn.
const DRAWN: (u64, u64) = (14, 40);

/// The declarations each drawn migration starts with, each with its verb, kind and number.
const FIRST: [(&str, &str, (u64, u64)); 3] = [
    ("add", "type T90 = { id: I64, v: I64 }", (0, 90)),
    ("add", "relation r90 : T90 key id", (1, 90)),
    ("define", "fn g90 (x: I64) -> I64 = x", (2, 90)),
];

/// Returns declaration `k`, of kind `kind`, over the ones `held` holds by their kinds: the verb an
/// operator adds it by and its text.
fn declaration(kind: u64, k: u64, held: &[(u64, u64)], rng: &mut Rng) -> (&'static str, String) {
    let of = |want: u64| -> Vec<u64> {
        let named = held.iter().filter(|(kind, _)| *kind == want);
        named.map(|(_, k)| *k).collect()
    };
    let mut one = |of: Vec<u64>| of.get(rng.below(of.len().max(1) as u64) as usize).copied();
    let (types, relations, functions) = (one(of(0)), one(of(1)), one(of(2)));
    let t = types.map_or("Absent".to_owned(), |t| format!("T{t}"));
    let r = relations.map_or("absent".to_owned(), |r| format!("r{r}"));
    let f = functions.map_or("absent".to_owned(), |f| format!("g{f}"));
    match kind {
        0 => ("add", format!("type T{k} = {{ id: I64, v: I64 }}")),
        1 => ("add", format!("relation r{k} : {t} key id index (v + {k})")),
        2 => ("define", format!("fn g{k} (x: I64) -> I64 = {f}(x) + {k}")),
        3 => (
            "add",
            format!("constraint c{k} = from x in {r} where {f}(x.v) == {k} select x"),
        ),
        4 => (
            "define",
            format!("fn g{k} () -> Set {t} = from x in {r} where x.v == {k} select x"),
        ),
        5 => ("define", format!("fn g{k} (x: I64) -> Bool = {f}(x)")),
        6 => ("define", format!("fn g{k} (x: I64) -> I64 = g{k}(x)")),
        7 => (
            "add",
            format!(
                "constraint c{k} = from x in {r} where count(s for s in sys::sessions) == {k} select x"
            ),
        ),
        8 => ("add", format!("relation r{k} : {t} key id index (w)")),
        9 => ("add", format!("relation r{k} : {t} key w")),
        10 => ("add", format!("type T{k} = {{ id: Absent{k} }}")),
        _ => (
            "define",
            format!("fn g{k} (x: I64) -> I64 = (from y in {r} select y)"),
        ),
    }
}

/// Returns why the schema of `held` and `text` after them, checked whole, refuses `text`.
fn whole(held: &[String], text: &str) -> Vec<String> {
    let texts = held.iter().map(String::as_str).chain([text]);
    let files: Vec<_> = texts
        .enumerate()
        .map(|(i, text)| {
            let file = parse_schema(&format!("module app\n{text}"), Options::default());
            (
                FileId::at(i),
                file.ok().expect("a drawn declaration parses"),
            )
        })
        .collect();
    let own = |ds: Vec<FileDiag>| {
        let own = ds.into_iter().filter(|d| d.file == FileId::at(held.len()));
        own.map(|d| d.diag.message).collect::<Vec<_>>()
    };
    match schema::build_ahead(&files, &[]) {
        Err(ds) => own(ds),
        Ok(schema) => check_schema(schema).err().map_or(Vec::new(), own),
    }
}

/// Each operator of a drawn migration of declarations is refused exactly where, and why, the schema
/// of those before it that were not and its own, built and checked whole from their text, refuses
/// its declaration.
#[test]
fn an_operator_is_refused_as_its_declaration_is_in_the_schema_checked_whole() {
    let (ops, seeds) = DRAWN;
    let before = (ALONE.checked(), EXTENDED.checked());
    let (mut refused, mut reasons) = (0, BTreeSet::new());
    for seed in 0..deep(seeds) {
        let mut rng = Rng::new(seed);
        let mut held: Vec<_> = FIRST.iter().map(|(.., held)| *held).collect();
        let mut texts: Vec<_> = FIRST.iter().map(|(_, d, _)| (*d).to_owned()).collect();
        let first: String = FIRST
            .iter()
            .map(|(verb, d, _)| format!("\n{verb} {d}"))
            .collect();
        let mut text = format!("module app\nadd module app{first}");
        let mut want = Vec::new();
        for k in 0..ops {
            let kind = if rng.below(3) == 0 {
                5 + rng.below(7)
            } else {
                rng.below(5)
            };
            let (verb, d) = declaration(kind, k, &held, &mut rng);
            text.push_str(&format!("\n{verb} {d}"));
            let why = whole(&texts, &d);
            if why.is_empty() {
                held.push((kind, k));
                texts.push(d);
            } else {
                refused += 1;
                reasons.insert(kind);
                want.push((k as usize + 1 + FIRST.len(), why));
            }
        }
        let m = parse_migration(&text, Options::default()).ok();
        let m = m.expect("a drawn migration parses");
        let start = Source::new(Vec::new()).expect("an empty source builds");
        let got = checking_every_hit(|| start.accept(&m, &text));
        let mut got = match got {
            Ok(_) => Vec::new(),
            Err(Failed::Refused(r)) => {
                let messages = r.operators.iter().map(|d| d.message.clone());
                r.blame().iter().copied().zip(messages).collect()
            }
            Err(Failed::Broken(d)) => panic!("seed {seed}: {}\n{text}", d.message),
        };
        got.sort();
        let mut want: Vec<_> = (want.into_iter())
            .flat_map(|(k, why)| why.into_iter().map(move |w| (k, w)))
            .collect();
        want.sort();
        assert_eq!(want, got, "seed {seed}:\n{text}");
    }
    let runs = deep(seeds) as usize;
    assert_reached("operators refused", refused, 2 * runs);
    assert_reached("kinds of declaration refused", reasons.len(), 7);
    let judged = (ALONE.checked() - before.0) as usize;
    assert_reached("declarations judged alone", judged, 8 * runs);
    let extended = (EXTENDED.checked() - before.1) as usize;
    assert_reached("builds extending the last", extended, 16 * runs);
}

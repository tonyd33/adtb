use super::*;
use crate::ids::Slot;
use crate::schema::build;
use crate::span::FileId;

/// Returns the key of the one unique or index of relation `items` that `clause` declares.
fn index_key(clause: &str) -> ObjectKey {
    let text = format!(
        "module app\ntype Status = Draft | Sent {{ at: I64 }}\n\
         type Item = {{ id: Key items, n: I64, s: Status }}\n\
         fn f (x: I64) -> I64 = x * 2\nrelation items : Item key id {clause}\n"
    );
    let parsed = crate::parse::parse_schema(&text, crate::parse::Options::default());
    let files = [(FileId::FIRST, parsed.ok().expect("the schema parses"))];
    let s = build(&files).unwrap_or_else(|ds| panic!("`{clause}` builds: {ds:?}"));
    let objs = objects(
        &s,
        &crate::schema::shared(&files),
        Some(crate::evolve::ELEMENT_REFS),
        &|_| true,
    );
    let keys = keyed(&objs, &|slot| s.ids().slot_id(slot)).expect("every object has an id");
    let at = objs
        .iter()
        .position(|o| matches!(o.slot(), Slot::Index(..)))
        .expect("the clause declares an index");
    keys[at].0.clone()
}

/// Two elements are one index when they are one expression up to parentheses, the qualification
/// of a name and the names of binders inside them.
#[test]
fn an_index_key_is_one_across_the_spellings_of_its_elements() {
    let classes: [&[&str]; 3] = [
        &["index (f(n))", "index (app::f(n))", "index ((app::f((n))))"],
        &[
            "index (match s | Draft -> 0 | Sent t -> t.at)",
            "index (match s | Status.Draft -> 0 | app::Sent u -> (u.at))",
        ],
        &["index (n)", "index ((n))"],
    ];
    let keys: Vec<Vec<ObjectKey>> = classes
        .iter()
        .map(|cs| cs.iter().map(|c| index_key(c)).collect())
        .collect();
    for (class, ks) in classes.iter().zip(&keys) {
        for (c, k) in class.iter().zip(ks) {
            assert_eq!(&ks[0], k, "`{c}` and `{}`", class[0]);
        }
    }
    for i in 0..keys.len() {
        for j in i + 1..keys.len() {
            assert_ne!(
                keys[i][0], keys[j][0],
                "`{}` and `{}`",
                classes[i][0], classes[j][0]
            );
        }
    }
}

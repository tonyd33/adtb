use super::{NEWEST_DESCRIPTOR, bundle_descriptor};

const SCHEMA: &str = "module app
add module app
add type Tagged a = { n: I64 }
add type Pair a b = { left: a, right: b }
add type Email = new Text
add type Pet { id: Key pets } = Cat | Dog | Fish
add relation pets : Pet key id generate sequence
";

/// Each type argument as a signature writes it, and the JSON the descriptor's table gives it.
const ARGUMENTS: [(&str, &str); 14] = [
    ("Text", r#"{"kind":"Text"}"#),
    ("(Decimal 2)", r#"{"kind":"Decimal","scale":2}"#),
    ("()", r#"{"kind":"record","fields":[]}"#),
    (
        "({ b: I64, a: Text })",
        r#"{"kind":"record","fields":[{"name":"b","type":{"kind":"I64"}},{"name":"a","type":{"kind":"Text"}}]}"#,
    ),
    (
        "(Found { at: Date } | Lost)",
        r#"{"kind":"sum","ctors":[{"tag":"1","name":"Found","fields":[{"name":"at","type":{"kind":"Date"}}]},{"tag":"2","name":"Lost","fields":[]}]}"#,
    ),
    (
        "(Set Email)",
        r#"{"kind":"set","element":{"kind":"declared","name":"app::Email","args":[],"ctors":null}}"#,
    ),
    (
        "(Key pets)",
        r#"{"kind":"key","relation":"app::pets","ctors":null}"#,
    ),
    (
        "(Key pets.Dog)",
        r#"{"kind":"key","relation":"app::pets","ctors":["Dog"]}"#,
    ),
    (
        "(Tag Pet)",
        r#"{"kind":"tag","of":{"kind":"declared","name":"app::Pet","args":[],"ctors":null}}"#,
    ),
    (
        "Pet",
        r#"{"kind":"declared","name":"app::Pet","args":[],"ctors":null}"#,
    ),
    (
        "Pet.(Cat | Fish)",
        r#"{"kind":"declared","name":"app::Pet","args":[],"ctors":["Cat","Fish"]}"#,
    ),
    (
        "Bool",
        r#"{"kind":"declared","name":"prelude::Bool","args":[],"ctors":null}"#,
    ),
    (
        "(Tagged Pet.Cat)",
        r#"{"kind":"declared","name":"app::Tagged","args":[{"kind":"declared","name":"app::Pet","args":[],"ctors":["Cat"]}],"ctors":null}"#,
    ),
    (
        "(Pair Text (Option I64))",
        r#"{"kind":"declared","name":"app::Pair","args":[{"kind":"Text"},{"kind":"declared","name":"prelude::Option","args":[{"kind":"I64"}],"ctors":null}],"ctors":null}"#,
    ),
];

/// Contract: a descriptor states the arguments of each declared type, as the table of type
/// arguments gives them, where the type is reached and in its order; formats 1 and 2 state none.
#[test]
fn a_descriptor_states_each_type_argument_as_its_table_gives_it() {
    let hash = "0a".repeat(32);
    for (written, stated) in ARGUMENTS {
        let bundle = format!(
            "bundle web-1.0 pins 1 ({hash}) edition \"2026-10\"\nimport app\n\
             query q (p: Pair (Tagged {written}) I64) -> Set I64 = from x in pets select 1\n"
        );
        let described = |format| {
            let text = bundle_descriptor(&[SCHEMA], &bundle, format)
                .unwrap_or_else(|e| panic!("{written}: {e}"));
            text.split_whitespace().collect::<String>()
        };
        let newest = described(NEWEST_DESCRIPTOR);
        let tagged = format!(
            r#"{{"kind":"record","name":"app::Tagged","args":[{stated}],"fields":[{{"name":"n""#
        );
        assert!(newest.contains(&tagged), "{written}: {newest}");
        let pair = format!(
            r#""name":"app::Pair","args":[{{"kind":"declared","name":"app::Tagged","args":[{stated}],"ctors":null}},{{"kind":"I64"}}]"#
        );
        assert!(newest.contains(&pair), "{written}: {newest}");
        for format in [1, 2] {
            assert!(!described(format).contains(r#""args""#), "{written}");
        }
    }
}

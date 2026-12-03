use super::*;

fn kinds(src: &str) -> Vec<Tok> {
    let (toks, diags) = lex(src);
    assert_eq!(diags, vec![]);
    toks.into_iter().map(|t| t.tok).collect()
}

#[test]
fn numbers() {
    assert_eq!(
        kinds("3 3.25 1e5 2.5E-3 90d 5min 30s 2e"),
        vec![
            Tok::Int,
            Tok::Decimal,
            Tok::Float,
            Tok::Float,
            Tok::Duration,
            Tok::Duration,
            Tok::Duration,
            Tok::Int,
            Tok::Lower,
            Tok::Eof
        ]
    );
}

#[test]
fn dot_after_int_is_not_decimal() {
    assert_eq!(
        kinds("x.1 1.f"),
        vec![
            Tok::Lower,
            Tok::Dot,
            Tok::Int,
            Tok::Int,
            Tok::Dot,
            Tok::Lower,
            Tok::Eof
        ]
    );
}

#[test]
fn comments_and_spacing() {
    let (toks, _) = lex("f(x) -- note\ng (y)");
    let spaced: Vec<bool> = toks.iter().map(|t| t.spaced).collect();
    assert_eq!(
        spaced,
        vec![true, false, false, false, true, true, false, false, true]
    );
}

#[test]
fn operators() {
    assert_eq!(
        kinds("== != <= >= ++ :: .< -> | _"),
        vec![
            Tok::EqEq,
            Tok::NotEq,
            Tok::Le,
            Tok::Ge,
            Tok::PlusPlus,
            Tok::ColonColon,
            Tok::DotLt,
            Tok::Arrow,
            Tok::Bar,
            Tok::Underscore,
            Tok::Eof
        ]
    );
}

#[test]
fn keywords_and_contextual_words() {
    assert_eq!(
        kinds("from add Key key"),
        vec![
            Tok::Kw(Kw::From),
            Tok::Lower,
            Tok::Upper,
            Tok::Kw(Kw::Key),
            Tok::Eof
        ]
    );
}

#[test]
fn text_escapes() {
    let src = r#""a\"b\n\u{e9}""#;
    assert_eq!(kinds(src), vec![Tok::Text, Tok::Eof]);
    assert_eq!(decode_text(src), "a\"b\n\u{e9}");
}

#[test]
fn a_bad_escape_ends_on_a_character_boundary() {
    for src in ["\"a\\", "\"a\\\u{e9}\"", "\"\\\u{1f600}", "\"\\"] {
        let (toks, diags) = lex(src);
        assert!(!diags.is_empty(), "{src:?}");
        for t in toks {
            assert!(src.get(t.span.range()).is_some(), "{src:?}: {t:?}");
        }
    }
}

#[test]
fn text_literals_are_nfc() {
    assert_eq!(decode_text("\"e\u{301}\""), "\u{e9}");
    assert_eq!(decode_text("\"e\\u{301}\""), "\u{e9}");
    assert_eq!(decode_text("\"\u{e9}\""), "\u{e9}");
    assert_eq!(decode_text("\"\u{212b}\""), "\u{c5}");
    assert_eq!(decode_text("\"\u{1e0b}\u{323}\""), "\u{1e0d}\u{307}");
}

#[test]
fn identifiers_are_ascii() {
    let (_, diags) = lex("caf\u{e9}");
    assert_eq!(diags.len(), 1);
    let (_, diags) = lex("cafe\u{301}");
    assert_eq!(diags.len(), 1);
}

#[test]
fn bad_escapes_are_refused() {
    let (_, diags) = lex(r#""\u{d800}" "\q" "open"#);
    assert_eq!(diags.len(), 3);
}

#[test]
fn leading_underscore_identifier_is_refused() {
    let (_, diags) = lex("_x");
    assert_eq!(diags.len(), 1);
}

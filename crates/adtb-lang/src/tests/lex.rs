use super::*;

#[test]
fn each_form_lexes_to_its_tokens() {
    for (src, want) in [
        (
            "x.1 1.f",
            &[
                Tok::Lower,
                Tok::Dot,
                Tok::Int,
                Tok::Int,
                Tok::Dot,
                Tok::Lower,
            ][..],
        ),
        (
            "== != <= >= ++ :: .< -> | _",
            &[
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
            ],
        ),
        (
            "from add Key key",
            &[Tok::Kw(Kw::From), Tok::Lower, Tok::Upper, Tok::Kw(Kw::Key)],
        ),
    ] {
        let (toks, diags) = lex(src);
        assert_eq!(Vec::<Diag>::new(), diags, "{src}");
        let got: Vec<Tok> = toks.into_iter().map(|t| t.tok).collect();
        assert_eq!([want, &[Tok::Eof]].concat(), got, "{src}");
    }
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

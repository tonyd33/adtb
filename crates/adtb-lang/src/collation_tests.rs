use super::*;
use adtb_testkit::refused_as;

#[test]
fn a_name_is_a_tag_and_the_supported_version() {
    let c = parse("de-u-ks-level2@cldr-49").unwrap();
    assert_eq!("de", c.locale);
    assert_eq!(Some(Strength::Secondary), c.strength);
    let c = parse("zh-Hant-TW@cldr-49").unwrap();
    assert_eq!("zh-Hant-TW", c.locale);
    assert_eq!(None, c.strength);
    let c = parse("en-u-kn-true-ka-shifted-kf-upper@cldr-49").unwrap();
    assert_eq!(Some(true), c.numeric);
    assert_eq!(Some(true), c.shifted);
    assert_eq!(Some(CaseFirst::Upper), c.case_first);
    let plain = |locale: &str| Collation {
        locale: locale.to_string(),
        strength: None,
        shifted: None,
        case_level: None,
        case_first: None,
        numeric: None,
        max_variable: None,
    };
    assert_eq!(Ok(plain("und")), parse("und@cldr-49"));
    assert_eq!(Ok(plain("es-419")), parse("es-419@cldr-49"));
}

#[test]
fn unversioned_and_unknown_names_are_refused() {
    let refused = |name: &str, reason: &str| refused_as(parse(name), &reason.to_string(), reason);
    refused(
        "de",
        "collation `de` names no version; write it as `name@version`",
    );
    refused(
        "de@icu-74",
        "collation `de@icu-74` names version `icu-74`; this database supports `cldr-49`",
    );
    for bad in [
        "@cldr-49",
        "DE@cldr-49",
        "german@cldr-49",
        "de-u@cldr-49",
        "de-u-ks@cldr-49",
        "de-u-ks-level9@cldr-49",
        "de-u-ks-level1-ks-level2@cldr-49",
        "de-u-co-phonebk@cldr-49",
        "de-x-private@cldr-49",
        "de-hant@cldr-49",
    ] {
        refused(
            bad,
            &format!("collation `{bad}` is not a collation this database supports"),
        );
    }
}

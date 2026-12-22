use adtb_testkit::Rng;
use adtb_testkit::certs::{Cert, Profile, always};
use adtb_testkit::profile::{assert_reached, sweep_until};
use sha2::{Digest, Sha256};

use super::{Attribute, Name, Presented, Value, end_point, subject};

fn issued(subject: &[(&str, &str)]) -> Cert {
    let (not_before, not_after) = always();
    Cert::authority("adtb test authority").issue(&Profile {
        subject,
        server: None,
        not_before,
        not_after,
    })
}

fn text(kind: &str, value: &str) -> Attribute {
    Attribute {
        kind: kind.to_owned(),
        value: Value::Text(value.to_owned()),
    }
}

/// RFC 4514: the relative names last first, each of its attributes, a value of a string type as
/// its characters.
#[test]
fn a_subject_reads_as_its_relative_names_last_first() {
    let cases: [(&[(&str, &str)], Name); 3] = [
        (&[("CN", "app")], Name(vec![vec![text("CN", "app")]])),
        (
            &[("O", "x.web.internal"), ("CN", "evil"), ("+OU", "y")],
            Name(vec![
                vec![text("CN", "evil"), text("OU", "y")],
                vec![text("O", "x.web.internal")],
            ]),
        ),
        (
            &[("O", "adtb tests"), ("CN", "#a,b+c\"d\\e<f>g;h ")],
            Name(vec![
                vec![text("CN", "#a,b+c\"d\\e<f>g;h ")],
                vec![text("O", "adtb tests")],
            ]),
        ),
    ];
    for (names, want) in cases {
        assert_eq!(Some(want), subject(&issued(names).der), "{names:?}");
    }
}

/// Returns whether `p` matches all of `t`, `*` matching any run, by trying every split.
fn reference(p: &[u8], t: &[u8]) -> bool {
    match p.split_first() {
        None => t.is_empty(),
        Some((b'*', rest)) => (0..=t.len()).any(|i| reference(rest, &t[i..])),
        Some((c, rest)) => t.first() == Some(c) && reference(rest, &t[1..]),
    }
}

/// Returns every string of at most `n` bytes drawn from `alphabet`.
fn strings(alphabet: &[u8], n: usize) -> Vec<String> {
    let mut all = vec![String::new()];
    let mut last = vec![String::new()];
    for _ in 0..n {
        last = (last.iter())
            .flat_map(|s| alphabet.iter().map(move |&c| format!("{s}{}", c as char)))
            .collect();
        all.extend(last.iter().cloned());
    }
    all
}

#[test]
fn a_user_pattern_matches_exactly_the_names_some_split_of_its_stars_covers() {
    let (patterns, users) = (strings(b"ab*", 5), strings(b"ab", 5));
    let mut both = [0; 2];
    for p in &patterns {
        for u in &users {
            let want = reference(p.as_bytes(), u.as_bytes());
            assert_eq!(
                want,
                Presented::User(u).matched_by(p),
                "{p:?} against {u:?}"
            );
            both[usize::from(want)] += 1;
        }
    }
    assert!(
        both.iter().all(|&n| n > 1000),
        "matches and misses: {both:?}"
    );
}

/// One character of a generated value: a literal, or in a pattern the wildcard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    Lit(u8),
    Wild,
}

/// A generated attribute: its type's short name and its value.
type Attr = (&'static str, Vec<Token>);

/// The characters of generated values: the separators and specials of RFC 4514 beside letters.
const ALPHABET: &[u8] = b"a.,+= *#\\\"";

const KINDS: [(&str, &str); 3] = [("CN", "2.5.4.3"), ("O", "2.5.4.10"), ("OU", "2.5.4.11")];

/// Returns the RFC 4514 text of `name`, each type spelled as `spell` picks: a literal `*` as
/// `\2a`, the wildcard as `*`.
fn render(name: &[Vec<Attr>], spell: &mut dyn FnMut(&'static str) -> String) -> String {
    let value = |tokens: &[Token]| {
        let mut out = String::new();
        for (i, t) in tokens.iter().enumerate() {
            let escaped = match *t {
                Token::Wild => {
                    out.push('*');
                    continue;
                }
                Token::Lit(b'*') => {
                    out.push_str("\\2a");
                    continue;
                }
                Token::Lit(c) => {
                    matches!(c, b',' | b'+' | b'"' | b'\\' | b';' | b'<' | b'>')
                        || (i == 0 && matches!(c, b' ' | b'#'))
                        || (i + 1 == tokens.len() && c == b' ')
                }
            };
            if let Token::Lit(c) = *t {
                if escaped {
                    out.push('\\');
                }
                out.push(char::from(c));
            }
        }
        out
    };
    let rdns: Vec<String> = (name.iter())
        .map(|rdn| {
            let attrs: Vec<String> = (rdn.iter())
                .map(|(kind, tokens)| format!("{}={}", spell(kind), value(tokens)))
                .collect();
            attrs.join("+")
        })
        .collect();
    rdns.join(",")
}

/// Returns a name of one to three relative names, each of one or two attributes, of literal
/// values of up to four characters.
fn drawn(rng: &mut Rng) -> Vec<Vec<Attr>> {
    let lit = |rng: &mut Rng| -> Vec<Token> {
        (0..rng.below(5))
            .map(|_| Token::Lit(*rng.pick(ALPHABET)))
            .collect()
    };
    (0..=rng.below(2))
        .map(|_| {
            (0..=rng.below(4) / 3)
                .map(|_| (rng.pick(&KINDS).0, lit(rng)))
                .collect()
        })
        .collect()
}

/// Returns `subject` with runs of its values replaced by wildcards, and at times a type
/// changed, two relative names merged or split, a character added, or its last relative name
/// or attribute dropped for a wildcard closing the value before.
fn pattern_of(rng: &mut Rng, subject: &[Vec<Attr>]) -> Vec<Vec<Attr>> {
    let mut p: Vec<Vec<Attr>> = subject.to_vec();
    for (_, tokens) in p.iter_mut().flatten() {
        let len = tokens.len() as u64;
        if rng.below(3) > 0 {
            let at = rng.below(len + 1) as usize;
            let cut = rng.below(len - at as u64 + 1) as usize;
            tokens.splice(at..at + cut, [Token::Wild]);
        }
        if rng.below(4) == 0 {
            let at = rng.below(tokens.len() as u64 + 1) as usize;
            tokens.insert(at, Token::Wild);
        }
    }
    match rng.below(8) {
        0 => {
            let rdn = rng.below(p.len() as u64) as usize;
            p[rdn][0].0 = rng.pick(&KINDS).0;
        }
        1 if p.len() > 1 => {
            let moved = p.remove(1);
            p[0].extend(moved);
        }
        2 if p[0].len() > 1 => {
            let moved = p[0].split_off(1);
            p.insert(1, moved);
        }
        3 => p[0][0].1.push(Token::Lit(*rng.pick(ALPHABET))),
        4 | 5 => {
            let last = p.last_mut().expect("a relative name");
            if last.len() > 1 {
                last.pop();
            } else if p.len() > 1 {
                p.pop();
            }
            let last = p.last_mut().and_then(|rdn| rdn.last_mut());
            last.expect("an attribute").1.push(Token::Wild);
        }
        _ => {}
    }
    p
}

/// Returns whether pattern `p` names `s`: the same shape and types, each value matched.
fn names(p: &[Vec<Attr>], s: &[Vec<Attr>]) -> bool {
    let bytes = |tokens: &[Token]| -> Vec<u8> {
        (tokens.iter())
            .map(|t| match t {
                Token::Wild => b'*',
                Token::Lit(b'*') => 1,
                Token::Lit(c) => *c,
            })
            .collect()
    };
    p.len() == s.len()
        && p.iter().zip(s).all(|(p, s)| {
            p.len() == s.len()
                && (p.iter().zip(s))
                    .all(|((pk, pv), (sk, sv))| pk == sk && reference(&bytes(pv), &bytes(sv)))
        })
}

/// Returns the subject `s` as a certificate states it.
fn as_name(s: &[Vec<Attr>]) -> Name {
    let value = |tokens: &[Token]| -> String {
        (tokens.iter())
            .map(|t| match t {
                Token::Lit(c) => char::from(*c),
                Token::Wild => unreachable!("a subject holds no wildcard"),
            })
            .collect()
    };
    let rdns = s
        .iter()
        .map(|rdn| (rdn.iter()).map(|(k, v)| text(k, &value(v))).collect());
    Name(rdns.collect())
}

/// RFC 4514 and the mapping rule of security.md: a pattern names a subject's relative names in
/// order, `*` matches within one value only and never across `,`, `+` or `=`, and a pattern
/// that does not parse matches nothing. The expected value is a match over the generated
/// structure, never over text. One floor counts patterns whose text, read as one run of
/// characters, matches the subject's text across a separator.
#[test]
fn a_subject_pattern_matches_within_one_value_and_never_across_a_separator() {
    let mut reached = [0usize; 4];
    sweep_until(0..4000, &mut |seed| {
        let rng = &mut Rng::new(seed);
        let subject = drawn(rng);
        let pattern = if rng.below(4) == 0 {
            drawn(rng)
        } else {
            pattern_of(rng, &subject)
        };
        let mut spell = |kind: &'static str| -> String {
            let dotted = KINDS.iter().find(|(k, _)| *k == kind).expect("a kind").1;
            match rng.below(4) {
                0 => kind.to_ascii_lowercase(),
                1 => dotted.to_owned(),
                _ => kind.to_owned(),
            }
        };
        let text = render(&pattern, &mut spell);
        let name = as_name(&subject);
        let want = names(&pattern, &subject);
        let presented = Presented::Subject(&name);
        assert_eq!(
            want,
            presented.matched_by(&text),
            "seed {seed}: {text:?} against {name:?}"
        );
        let flat = render(&subject, &mut |k| k.to_owned());
        let flat_pattern = render(&pattern, &mut |k| k.to_owned());
        reached[usize::from(want)] += 1;
        if !want && reference(flat_pattern.as_bytes(), flat.as_bytes()) {
            reached[2] += 1;
        }
        for broken in [format!("{text}\\"), format!("{text},"), format!("{text};")] {
            reached[3] += usize::from(want);
            assert!(
                !presented.matched_by(&broken),
                "seed {seed}: the unparsable {broken:?} matches {name:?}"
            );
        }
        reached.iter().any(|&n| n < 200)
    });
    let [misses, matches, spans, broken] = reached;
    assert_reached("misses", misses, 200);
    assert_reached("matches", matches, 200);
    assert_reached("text matches across a separator", spans, 200);
    assert_reached("unparsable forms of matching patterns", broken, 200);
}

/// RFC 4514: a value of no string type reads as `#` and the hex of its whole DER, which a
/// pattern names only so, never by a wildcard.
#[test]
fn a_value_of_no_string_type_matches_only_its_hex_form() {
    let name = Name(vec![vec![Attribute {
        kind: "CN".to_owned(),
        value: Value::Der(vec![0x02, 0x01, 0x05]),
    }]]);
    let cases = [
        ("CN=#020105", true),
        ("cn=#020105", true),
        ("CN=#020106", false),
        ("CN=#02010", false),
        ("CN=*", false),
        ("CN=\\#020105", false),
    ];
    for (pattern, want) in cases {
        assert_eq!(
            want,
            Presented::Subject(&name).matched_by(pattern),
            "{pattern}"
        );
    }
}

/// RFC 5929: an Ed25519 certificate's signature names no hash, and SHA256 binds it.
#[test]
fn the_end_point_of_an_ed25519_certificate_is_its_sha_256() {
    let c = issued(&[("CN", "db.test")]);
    assert_eq!(Some(Sha256::digest(&c.der).to_vec()), end_point(&c.der));
    assert_eq!(None, end_point(&c.der[1..]));
}

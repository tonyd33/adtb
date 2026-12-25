//! What the protocol reads of an X.509 certificate: its subject, which a listener's mapping
//! patterns match, and the `tls-server-end-point` channel binding data of a server's.

use sha2::{Digest, Sha256, Sha384, Sha512};

/// One DER element: its tag and its contents.
struct Tlv<'a> {
    tag: u8,
    body: &'a [u8],
}

/// Returns the element at the front of `input` and moves `input` past it, or `None` when the
/// bytes are no DER element of a definite length.
fn next<'a>(input: &mut &'a [u8]) -> Option<Tlv<'a>> {
    let (&tag, rest) = input.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let (bytes, after) = rest.split_at(n);
        rest = after;
        bytes.iter().fold(0, |acc, &b| (acc << 8) | usize::from(b))
    };
    if rest.len() < len {
        return None;
    }
    let (body, after) = rest.split_at(len);
    *input = after;
    Some(Tlv { tag, body })
}

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const OID: u8 = 0x06;

/// The parts of a certificate its hash is chosen by.
struct CertParts<'c> {
    /// The elements of its TBSCertificate.
    tbs: &'c [u8],
    /// Its signature algorithm's identifier.
    alg: &'c [u8],
}

/// Returns the elements of `cert`'s TBSCertificate and its signature algorithm's identifier.
fn parts(cert: &[u8]) -> Option<CertParts<'_>> {
    let mut input = cert;
    let whole = next(&mut input).filter(|t| t.tag == SEQUENCE && input.is_empty())?;
    let mut body = whole.body;
    let tbs = next(&mut body).filter(|t| t.tag == SEQUENCE)?;
    let alg = next(&mut body).filter(|t| t.tag == SEQUENCE)?;
    let mut alg = alg.body;
    let oid = next(&mut alg).filter(|t| t.tag == OID)?;
    Some(CertParts {
        tbs: tbs.body,
        alg: oid.body,
    })
}

/// Returns the `tls-server-end-point` channel binding data of the DER certificate `cert`: its
/// hash by the hash of its signature algorithm, SHA256 for MD5, SHA1 and Ed25519. Returns
/// `None` for an algorithm whose hash it does not know.
pub fn end_point(cert: &[u8]) -> Option<Vec<u8>> {
    const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
    const ECDSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04];
    const ED25519: &[u8] = &[0x2b, 0x65, 0x70];
    let CertParts { alg: oid, .. } = parts(cert)?;
    let bits = match oid {
        ED25519 => 256,
        _ => match (oid.strip_prefix(RSA), oid.strip_prefix(ECDSA)) {
            (Some([4 | 5 | 11]), _) | (_, Some([1] | [3, 2])) => 256,
            (Some([12]), _) | (_, Some([3, 3])) => 384,
            (Some([13]), _) | (_, Some([3, 4])) => 512,
            _ => return None,
        },
    };
    Some(match bits {
        256 => Sha256::digest(cert).to_vec(),
        384 => Sha384::digest(cert).to_vec(),
        _ => Sha512::digest(cert).to_vec(),
    })
}

/// A distinguished name in RFC 4514 order: its relative names, the last the DER holds first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Name(pub Vec<Rdn>);

/// A relative name: its attributes in the order the DER holds them.
pub type Rdn = Vec<Attribute>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribute {
    /// The type's short name in upper case, or its dotted identifier when it has none.
    pub kind: String,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// A value of a string type, as its characters.
    Text(String),
    /// A value of any other type, or of a string type that is not UTF-8, as its whole DER.
    Der(Vec<u8>),
}

/// Returns the subject of the DER certificate `cert`, or `None` when `cert` does not parse.
pub fn subject(cert: &[u8]) -> Option<Name> {
    let CertParts { mut tbs, .. } = parts(cert)?;
    if tbs.first() == Some(&0xa0) {
        next(&mut tbs)?;
    }
    for _ in 0..4 {
        next(&mut tbs)?;
    }
    let name = next(&mut tbs).filter(|t| t.tag == SEQUENCE)?;
    let mut rdns = Vec::new();
    let mut input = name.body;
    while !input.is_empty() {
        let set = next(&mut input).filter(|t| t.tag == SET && !t.body.is_empty())?;
        let mut attrs = Vec::new();
        let mut members = set.body;
        while !members.is_empty() {
            let pair = next(&mut members).filter(|t| t.tag == SEQUENCE)?;
            let mut pair = pair.body;
            let oid = next(&mut pair).filter(|t| t.tag == OID)?;
            let whole = pair;
            let value = next(&mut pair).filter(|_| pair.is_empty())?;
            attrs.push(Attribute {
                kind: kind(dotted(oid.body)?),
                value: value_of(&value, whole),
            });
        }
        rdns.push(attrs);
    }
    rdns.reverse();
    Some(Name(rdns))
}

/// The short names of the attribute types RFC 4514 names, with their dotted identifiers.
const SHORT: [(&str, &str); 9] = [
    ("CN", "2.5.4.3"),
    ("C", "2.5.4.6"),
    ("L", "2.5.4.7"),
    ("ST", "2.5.4.8"),
    ("STREET", "2.5.4.9"),
    ("O", "2.5.4.10"),
    ("OU", "2.5.4.11"),
    ("UID", "0.9.2342.19200300.100.1.1"),
    ("DC", "0.9.2342.19200300.100.1.25"),
];

/// Returns the short name of the attribute type whose dotted identifier is `dotted`, else
/// `dotted`.
fn kind(dotted: String) -> String {
    match SHORT.iter().find(|(_, d)| *d == dotted) {
        Some((short, _)) => (*short).to_owned(),
        None => dotted,
    }
}

/// Returns the dotted form of the DER identifier `oid`, or `None` when its last arc is cut off.
fn dotted(oid: &[u8]) -> Option<String> {
    if oid.last().is_none_or(|b| b & 0x80 != 0) {
        return None;
    }
    let mut arcs = Vec::new();
    let mut n: u64 = 0;
    for &b in oid {
        n = n.checked_mul(128)? | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            arcs.push(n);
            n = 0;
        }
    }
    let (&first, rest) = arcs.split_first()?;
    let (a, b) = if first < 80 {
        (first / 40, first % 40)
    } else {
        (2, first - 80)
    };
    let mut out = format!("{a}.{b}");
    for arc in rest {
        out.push_str(&format!(".{arc}"));
    }
    Some(out)
}

/// Returns attribute value `value`, whose whole DER is `whole`.
fn value_of(value: &Tlv<'_>, whole: &[u8]) -> Value {
    const STRINGS: [u8; 4] = [0x0c, 0x13, 0x14, 0x16];
    let text = (STRINGS.contains(&value.tag))
        .then(|| std::str::from_utf8(value.body).ok())
        .flatten();
    match text {
        Some(text) => Value::Text(text.to_owned()),
        None => Value::Der(whole.to_vec()),
    }
}

/// What a peer presents for a listener's mapping to match.
#[derive(Clone, Copy, Debug)]
pub enum Presented<'a> {
    /// The OS user name of a Unix socket's peer.
    User(&'a str),
    /// The subject of a TLS client's certificate.
    Subject(&'a Name),
}

impl Presented<'_> {
    /// Returns whether mapping pattern `pattern` matches it. For a user, `*` matches any run of
    /// characters. For a subject, `pattern` is an RFC 4514 name that matches a subject of the
    /// same relative names, each of the same attributes in the same order, each of the same
    /// type and a value it matches, an unescaped `*` matching any run of characters within one
    /// value. A pattern that does not parse as RFC 4514 matches no subject.
    pub fn matched_by(&self, pattern: &str) -> bool {
        match self {
            Presented::User(user) => glob(&pattern.split('*').collect::<Vec<_>>(), user),
            Presented::Subject(name) => {
                parse(pattern).is_some_and(|wanted| subject_matches(&wanted, name))
            }
        }
    }
}

/// What one attribute of a pattern matches: a string value by its literal runs between
/// wildcards, or a value of the DER `#` and hex state.
enum Wanted {
    Glob(Vec<String>),
    Der(Vec<u8>),
}

type Pattern = Vec<Vec<(String, Wanted)>>;

fn subject_matches(wanted: &Pattern, name: &Name) -> bool {
    let attribute = |(kind, want): &(String, Wanted), a: &Attribute| {
        *kind == a.kind
            && match (want, &a.value) {
                (Wanted::Glob(runs), Value::Text(text)) => glob(runs, text),
                (Wanted::Der(der), Value::Der(have)) => der == have,
                _ => false,
            }
    };
    wanted.len() == name.0.len()
        && wanted
            .iter()
            .zip(&name.0)
            .all(|(w, rdn)| w.len() == rdn.len() && w.iter().zip(rdn).all(|(w, a)| attribute(w, a)))
}

/// Returns whether the runs `runs`, each joined to the next by a wildcard matching any run of
/// characters, match all of `text`.
fn glob<S: AsRef<str>>(runs: &[S], text: &str) -> bool {
    let Some((first, rest)) = runs.split_first() else {
        return text.is_empty();
    };
    let Some(mut rest_text) = text.strip_prefix(first.as_ref()) else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return rest_text.is_empty();
    };
    for run in middle {
        let run = run.as_ref();
        match rest_text.find(run) {
            Some(at) => rest_text = &rest_text[at + run.len()..],
            None => return false,
        }
    }
    rest_text.ends_with(last.as_ref())
}

/// Returns the RFC 4514 name `text` as a pattern, or `None` when it does not parse.
fn parse(text: &str) -> Option<Pattern> {
    let mut rdns = Vec::new();
    if text.is_empty() {
        return Some(rdns);
    }
    let mut rest = text.as_bytes();
    let mut rdn = Vec::new();
    loop {
        let at = rest.iter().position(|&b| b == b'=')?;
        let kind = attribute_type(&rest[..at])?;
        let (value, after) = attribute_value(&rest[at + 1..])?;
        rdn.push((kind, value));
        let Some((&separator, more)) = after.split_first() else {
            rdns.push(rdn);
            return Some(rdns);
        };
        if separator == b',' {
            rdns.push(std::mem::take(&mut rdn));
        }
        rest = more;
    }
}

/// Returns the attribute type `text` names, by the same name a subject's attribute has, or
/// `None` when it is neither a name nor a dotted identifier.
fn attribute_type(text: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(text).ok()?;
    let (first, rest) = text.as_bytes().split_first()?;
    if first.is_ascii_alphabetic() {
        let name = rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-');
        return name.then(|| text.to_ascii_uppercase());
    }
    let numbers = text.split('.').all(|n| {
        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (n == "0" || !n.starts_with('0'))
    });
    (numbers && text.contains('.')).then(|| kind(text.to_owned()))
}

/// Returns the attribute value at the front of `input` and the rest from the `,` or `+` that
/// ends it, or `None` when it is no RFC 4514 value.
fn attribute_value(input: &[u8]) -> Option<(Wanted, &[u8])> {
    let end = value_end(input)?;
    let (value, rest) = input.split_at(end);
    if let Some(hex) = value.strip_prefix(b"#") {
        if hex.is_empty() || hex.len() % 2 == 1 {
            return None;
        }
        let der = hex.chunks(2).map(hex_pair).collect::<Option<_>>()?;
        return Some((Wanted::Der(der), rest));
    }
    let mut runs = Vec::new();
    let mut run = Vec::new();
    let mut i = 0;
    while i < value.len() {
        let b = value[i];
        let bare_space = b == b' ' && (i == 0 || i + 1 == value.len());
        if matches!(b, b'"' | b';' | b'<' | b'>' | 0) || bare_space {
            return None;
        }
        match b {
            b'*' => runs.push(String::from_utf8(std::mem::take(&mut run)).ok()?),
            b'\\' => {
                let escaped = *value.get(i + 1)?;
                if b"\\\"+,;<> #=".contains(&escaped) {
                    run.push(escaped);
                    i += 1;
                } else {
                    run.push(hex_pair(value.get(i + 1..i + 3)?)?);
                    i += 2;
                }
            }
            _ => run.push(b),
        }
        i += 1;
    }
    runs.push(String::from_utf8(run).ok()?);
    Some((Wanted::Glob(runs), rest))
}

/// Returns where the value at the front of `input` ends: at its first unescaped `,` or `+`, or
/// at the end. Returns `None` when a `\` ends it.
fn value_end(input: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b',' | b'+' => return Some(i),
            b'\\' if i + 1 == input.len() => return None,
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    Some(input.len())
}

fn hex_pair(pair: &[u8]) -> Option<u8> {
    let digit = |b: u8| char::from(b).to_digit(16);
    match pair {
        [hi, lo] => u8::try_from(digit(*hi)? * 16 + digit(*lo)?).ok(),
        _ => None,
    }
}

#[cfg(test)]
#[path = "tests/cert.rs"]
mod tests;

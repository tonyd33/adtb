//! What the protocol reads of an X.509 certificate: its subject as a mapping pattern matches it,
//! and the `tls-server-end-point` channel binding data of a server's.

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

/// Returns the elements of `cert`'s TBSCertificate and its signature algorithm's identifier.
fn parts(cert: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut input = cert;
    let whole = next(&mut input).filter(|t| t.tag == SEQUENCE && input.is_empty())?;
    let mut body = whole.body;
    let tbs = next(&mut body).filter(|t| t.tag == SEQUENCE)?;
    let alg = next(&mut body).filter(|t| t.tag == SEQUENCE)?;
    let mut alg = alg.body;
    let oid = next(&mut alg).filter(|t| t.tag == OID)?;
    Some((tbs.body, oid.body))
}

/// Returns the `tls-server-end-point` channel binding data of the DER certificate `cert`: its
/// hash by the hash of its signature algorithm, SHA256 for MD5, SHA1 and Ed25519. Returns
/// `None` for an algorithm whose hash it does not know.
pub fn end_point(cert: &[u8]) -> Option<Vec<u8>> {
    const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
    const ECDSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04];
    const ED25519: &[u8] = &[0x2b, 0x65, 0x70];
    let (_, oid) = parts(cert)?;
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

/// Returns the subject of the DER certificate `cert` as the string of RFC 4514: its relative
/// names last first, joined by `,`, each attribute `TYPE=value`, the type by its short name or
/// dotted identifier and a value of no string type as `#` and its DER in hex. Returns `None`
/// when `cert` does not parse.
pub fn subject(cert: &[u8]) -> Option<String> {
    let (mut tbs, _) = parts(cert)?;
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
        let set = next(&mut input).filter(|t| t.tag == SET)?;
        let mut attrs = Vec::new();
        let mut members = set.body;
        while !members.is_empty() {
            let pair = next(&mut members).filter(|t| t.tag == SEQUENCE)?;
            let mut pair = pair.body;
            let oid = next(&mut pair).filter(|t| t.tag == OID)?;
            let whole = pair;
            let value = next(&mut pair).filter(|_| pair.is_empty())?;
            attrs.push(format!("{}={}", attribute(oid.body)?, text(&value, whole)));
        }
        rdns.push(attrs.join("+"));
    }
    rdns.reverse();
    Some(rdns.join(","))
}

/// Returns the short name of attribute type `oid`, else its dotted form.
fn attribute(oid: &[u8]) -> Option<String> {
    const X520: &[u8] = &[0x55, 0x04];
    const PILOT: &[u8] = &[0x09, 0x92, 0x26, 0x89, 0x93, 0xf2, 0x2c, 0x64, 0x01];
    let short = match (oid.strip_prefix(X520), oid.strip_prefix(PILOT)) {
        (Some([3]), _) => "CN",
        (Some([6]), _) => "C",
        (Some([7]), _) => "L",
        (Some([8]), _) => "ST",
        (Some([9]), _) => "STREET",
        (Some([10]), _) => "O",
        (Some([11]), _) => "OU",
        (_, Some([1])) => "UID",
        (_, Some([25])) => "DC",
        _ => return dotted(oid),
    };
    Some(short.to_owned())
}

fn dotted(oid: &[u8]) -> Option<String> {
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

/// Returns the RFC 4514 text of attribute value `value`, whose whole DER is `whole`.
fn text(value: &Tlv<'_>, whole: &[u8]) -> String {
    const STRINGS: [u8; 4] = [0x0c, 0x13, 0x14, 0x16];
    let plain = (STRINGS.contains(&value.tag))
        .then(|| std::str::from_utf8(value.body).ok())
        .flatten();
    let Some(plain) = plain else {
        return whole.iter().fold("#".to_owned(), |mut s, b| {
            s.push_str(&format!("{b:02x}"));
            s
        });
    };
    let last = plain.chars().count().saturating_sub(1);
    let mut out = String::new();
    for (i, c) in plain.chars().enumerate() {
        let special = matches!(c, '"' | '+' | ',' | ';' | '<' | '>' | '\\')
            || (i == 0 && matches!(c, '#' | ' '))
            || (i == last && c == ' ');
        if c == '\0' {
            out.push_str("\\00");
            continue;
        }
        if special {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
#[path = "tests/cert.rs"]
mod tests;

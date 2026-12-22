//! Ed25519 X.509 certificates made at test time: an authority, and the server and client
//! certificates it issues, each with its PKCS#8 key.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

/// A certificate and its key.
pub struct Cert {
    /// The certificate's DER.
    pub der: Vec<u8>,
    /// The key's PKCS#8 DER.
    pub key: Vec<u8>,
    subject: Vec<u8>,
    pair: Ed25519KeyPair,
}

impl std::fmt::Debug for Cert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cert").finish_non_exhaustive()
    }
}

/// What a certificate states besides its key.
#[derive(Clone, Copy, Debug)]
pub struct Profile<'a> {
    /// Its subject's attributes in order, each a type of `CN`, `O` and `OU` and a value; a type
    /// written with a leading `+` joins the relative name of the attribute before it.
    pub subject: &'a [(&'a str, &'a str)],
    /// The server a server's certificate is for: an IP address, or else a DNS name.
    pub server: Option<&'a str>,
    pub not_before: SystemTime,
    pub not_after: SystemTime,
}

/// Returns 1990-01-01 and 2049-12-31, a validity holding every clock a test runs at.
pub fn always() -> (SystemTime, SystemTime) {
    (
        UNIX_EPOCH + Duration::from_secs(631_152_000),
        UNIX_EPOCH + Duration::from_secs(2_524_521_600),
    )
}

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = body.len();
    if len < 0x80 {
        out.push(u8::try_from(len).expect("below 0x80"));
    } else {
        let bytes = len.to_be_bytes();
        let skip = bytes.iter().take_while(|&&b| b == 0).count();
        out.push(0x80 | u8::try_from(bytes.len() - skip).expect("a few bytes"));
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(body);
    out
}

fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

const ED25519: &[u8] = &[0x06, 0x03, 0x2b, 0x65, 0x70];

fn name(attrs: &[(&str, &str)]) -> Vec<u8> {
    let mut rdns: Vec<Vec<u8>> = Vec::new();
    for (ty, value) in attrs {
        let (joined, ty) = match ty.strip_prefix('+') {
            Some(ty) => (true, ty),
            None => (false, *ty),
        };
        let arc = match ty {
            "CN" => 3,
            "O" => 10,
            "OU" => 11,
            other => panic!("a test names no attribute type {other}"),
        };
        let pair = seq(&[
            vec![0x06, 0x03, 0x55, 0x04, arc],
            tlv(0x0c, value.as_bytes()),
        ]);
        match rdns.last_mut() {
            Some(rdn) if joined => rdn.extend(pair),
            _ => rdns.push(pair),
        }
    }
    let sets: Vec<Vec<u8>> = rdns.iter().map(|rdn| tlv(0x31, rdn)).collect();
    seq(&sets)
}

/// Returns `t` as an ASN.1 UTCTime.
fn utc(t: SystemTime) -> Vec<u8> {
    let secs = t.duration_since(UNIX_EPOCH).expect("after 1970").as_secs();
    let days = i64::try_from(secs / 86_400).expect("a day count");
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    assert!((1950..2050).contains(&year), "a UTCTime year: {year}");
    let text = format!(
        "{:02}{month:02}{day:02}{:02}{:02}{:02}Z",
        year % 100,
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    );
    tlv(0x17, text.as_bytes())
}

fn fresh() -> (Vec<u8>, Ed25519KeyPair) {
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("a key");
    let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref()).expect("the key reads back");
    (doc.as_ref().to_vec(), pair)
}

/// Returns the certificate of `profile` for the key `pair`, issued and signed by `issuer`, or by
/// itself when `None`, an authority when `ca`.
fn sign(
    profile: &Profile<'_>,
    pair: &Ed25519KeyPair,
    issuer: Option<(&[u8], &Ed25519KeyPair)>,
    ca: bool,
) -> Vec<u8> {
    let subject = name(profile.subject);
    let (issuer_name, signer) = issuer.unwrap_or((&subject, pair));
    let mut serial = [0; 8];
    ring::rand::SecureRandom::fill(&SystemRandom::new(), &mut serial).expect("entropy");
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    let spki = seq(&[
        seq(&[ED25519.to_vec()]),
        tlv(0x03, &[&[0][..], pair.public_key().as_ref()].concat()),
    ]);
    let basic = if ca {
        seq(&[vec![0x01, 0x01, 0xff]])
    } else {
        seq(&[])
    };
    let mut extensions = vec![seq(&[
        vec![0x06, 0x03, 0x55, 0x1d, 0x13],
        vec![0x01, 0x01, 0xff],
        tlv(0x04, &basic),
    ])];
    if let Some(server) = profile.server {
        let name = match server.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => tlv(0x87, &ip.octets()),
            Ok(std::net::IpAddr::V6(ip)) => tlv(0x87, &ip.octets()),
            Err(_) => tlv(0x82, server.as_bytes()),
        };
        let names = seq(&[name]);
        extensions.push(seq(&[
            vec![0x06, 0x03, 0x55, 0x1d, 0x11],
            tlv(0x04, &names),
        ]));
    }
    let tbs = seq(&[
        tlv(0xa0, &[0x02, 0x01, 0x02]),
        tlv(0x02, &serial),
        seq(&[ED25519.to_vec()]),
        issuer_name.to_vec(),
        seq(&[utc(profile.not_before), utc(profile.not_after)]),
        subject,
        spki,
        tlv(0xa3, &seq(&extensions)),
    ]);
    let signature = signer.sign(&tbs);
    seq(&[
        tbs,
        seq(&[ED25519.to_vec()]),
        tlv(0x03, &[&[0][..], signature.as_ref()].concat()),
    ])
}

impl Cert {
    /// Returns a self-signed authority named by `cn`, valid [`always`].
    pub fn authority(cn: &str) -> Cert {
        let (not_before, not_after) = always();
        let profile = Profile {
            subject: &[("CN", cn)],
            server: None,
            not_before,
            not_after,
        };
        let (key, pair) = fresh();
        let der = sign(&profile, &pair, None, true);
        Cert {
            der,
            key,
            subject: name(profile.subject),
            pair,
        }
    }

    /// Returns a certificate of `profile` on a fresh key that it issues.
    pub fn issue(&self, profile: &Profile<'_>) -> Cert {
        let (key, pair) = fresh();
        let der = sign(profile, &pair, Some((&self.subject, &self.pair)), false);
        Cert {
            der,
            key,
            subject: name(profile.subject),
            pair,
        }
    }
}

/// Returns `der` as a PEM block labelled `label`.
pub fn pem(label: &str, der: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in der.chunks(3) {
        let n =
            (chunk.iter().enumerate()).fold(0u32, |a, (i, &b)| a | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in text.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

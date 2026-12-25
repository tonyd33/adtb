//! SCRAM over SHA256 (RFC 5802, RFC 7677) as the protocol carries it: the role is the Hello's, so
//! the username attribute is empty, and over TLS the channel binding is `tls-server-end-point`.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

/// The iteration count of a verifier the engine stores.
pub const ITERATIONS: u32 = 4096;
/// The iteration counts a client accepts from a server.
pub const CLIENT_ITERATIONS: std::ops::RangeInclusive<u32> = 4096..=1_000_000;
/// The bytes of a verifier's salt.
pub const SALT: usize = 16;
/// The random bytes of each side's nonce.
pub const NONCE: usize = 18;

const PLUS_HEADER: &str = "p=tls-server-end-point,,";

/// A role's stored SCRAM credential, from which its password cannot be read back.
#[derive(Clone, PartialEq, Eq)]
pub struct Verifier {
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier")
            .field("iterations", &self.iterations)
            .finish_non_exhaustive()
    }
}

fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    m.update(data);
    m.finalize().into_bytes().into()
}

fn salted(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let normal: String = password.nfkc().collect();
    let mut out = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(normal.as_bytes(), salt, iterations, &mut out);
    out
}

impl Verifier {
    /// Returns the verifier of `password` under `salt` and `iterations`, the password normalized
    /// to NFKC.
    pub fn new(password: &str, salt: &[u8], iterations: u32) -> Verifier {
        let salted = salted(password, salt, iterations);
        Verifier {
            salt: salt.to_vec(),
            iterations,
            stored_key: Sha256::digest(hmac(&salted, b"Client Key")).into(),
            server_key: hmac(&salted, b"Server Key"),
        }
    }
}

/// Returns `a` and `b` equal, taking the same time wherever they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Returns `bytes` in padded base64.
pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, &b)| acc | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Returns the bytes of padded base64 `text`, or `None` when it is not that.
pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::new();
    for (q, quad) in text.chunks(4).enumerate() {
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && q + 1 != text.len() / 4) {
            return None;
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            let v = ALPHABET.iter().position(|&a| a == c)?;
            n = n << 6 | u32::try_from(v).ok()?;
        }
        n <<= 6 * pad;
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..4 - pad]);
    }
    (base64(&out).as_bytes() == text).then_some(out)
}

/// Why an exchange failed. The server answers each alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// A message is not of the form the exchange takes.
    Malformed,
    /// The channel binding names another channel or none where one is required.
    Binding,
    /// The nonce is not the one the exchange holds.
    Nonce,
    /// The proof does not match the verifier.
    Proof,
    /// The server's signature does not match the password.
    Signature,
    /// The server's iteration count lies outside [`CLIENT_ITERATIONS`].
    Iterations,
}

/// Returns the attribute `name` at the front of `text`, and what follows its comma, `None`
/// without one.
fn attr(text: &str, name: char) -> Result<(&str, Option<&str>), Failure> {
    let rest = text
        .strip_prefix(name)
        .and_then(|t| t.strip_prefix('='))
        .ok_or(Failure::Malformed)?;
    Ok(match rest.split_once(',') {
        Some((value, rest)) => (value, Some(rest)),
        None => (rest, None),
    })
}

/// An attribute at the front of a text, and what follows its comma.
struct AttrBefore<'t> {
    value: &'t str,
    rest: &'t str,
}

/// Returns the attribute `name` at the front of `text`, and what follows its comma, which another
/// attribute must.
fn attr_before(text: &str, name: char) -> Result<AttrBefore<'_>, Failure> {
    let (value, rest) = attr(text, name)?;
    Ok(AttrBefore {
        value,
        rest: rest.ok_or(Failure::Malformed)?,
    })
}

fn printable_nonce(nonce: &str) -> bool {
    !nonce.is_empty()
        && nonce
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b',')
}

/// The server's side of one exchange, between its challenge and the client's final message.
pub struct Server {
    header: String,
    first_bare: String,
    server_first: String,
    nonce: String,
    verifier: Verifier,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").finish_non_exhaustive()
    }
}

impl Server {
    /// Answer the client-first message `first` with a challenge under `verifier`, the server's
    /// nonce `nonce` appended to the client's. With `plus`, the client must ask for
    /// `tls-server-end-point`; without, it must ask for no binding.
    pub fn challenge(
        first: &[u8],
        verifier: Verifier,
        nonce: &[u8; NONCE],
        plus: bool,
    ) -> Result<Server, Failure> {
        let first = std::str::from_utf8(first).map_err(|_| Failure::Malformed)?;
        let (header, bare) = if let Some(bare) = first.strip_prefix(PLUS_HEADER) {
            (PLUS_HEADER, bare)
        } else if let Some(bare) = first.strip_prefix("n,,") {
            ("n,,", bare)
        } else if let Some(bare) = first.strip_prefix("y,,") {
            ("y,,", bare)
        } else {
            return Err(Failure::Malformed);
        };
        if plus != (header == PLUS_HEADER) {
            return Err(Failure::Binding);
        }
        let client_nonce = bare
            .strip_prefix("n=,r=")
            .filter(|n| printable_nonce(n))
            .ok_or(Failure::Malformed)?;
        let nonce = format!("{client_nonce}{}", base64(nonce));
        let server_first = format!(
            "r={nonce},s={},i={}",
            base64(&verifier.salt),
            verifier.iterations
        );
        Ok(Server {
            header: header.to_owned(),
            first_bare: bare.to_owned(),
            server_first,
            nonce,
            verifier,
        })
    }

    pub fn server_first(&self) -> &[u8] {
        self.server_first.as_bytes()
    }

    /// Check the client-final message `last` against the channel's binding data `channel`, empty
    /// for none. Returns the server-final message.
    pub fn finish(&self, last: &[u8], channel: &[u8]) -> Result<Vec<u8>, Failure> {
        let last = std::str::from_utf8(last).map_err(|_| Failure::Malformed)?;
        let AttrBefore {
            value: binding,
            rest,
        } = attr_before(last, 'c')?;
        let AttrBefore { value: nonce, rest } = attr_before(rest, 'r')?;
        let (proof, rest) = attr(rest, 'p')?;
        if rest.is_some() {
            return Err(Failure::Malformed);
        }
        let proof = unbase64(proof).filter(|p| p.len() == 32);
        let proof = proof.ok_or(Failure::Malformed)?;
        let mut bound = self.header.as_bytes().to_vec();
        if self.header == PLUS_HEADER {
            bound.extend_from_slice(channel);
        }
        if unbase64(binding).as_deref() != Some(&bound[..]) {
            return Err(Failure::Binding);
        }
        if nonce != self.nonce {
            return Err(Failure::Nonce);
        }
        let without = &last[..last.len() - proof_len(last)];
        let auth = format!("{},{},{without}", self.first_bare, self.server_first);
        let signature = hmac(&self.verifier.stored_key, auth.as_bytes());
        let key: Vec<u8> = proof.iter().zip(signature).map(|(p, s)| p ^ s).collect();
        if !same(&Sha256::digest(&key), &self.verifier.stored_key) {
            return Err(Failure::Proof);
        }
        let server = hmac(&self.verifier.server_key, auth.as_bytes());
        Ok(format!("v={}", base64(&server)).into_bytes())
    }
}

/// Returns the bytes of `,p=...` at the end of the client-final message `last`.
fn proof_len(last: &str) -> usize {
    last.rfind(",p=").map_or(0, |at| last.len() - at)
}

/// The client's side of one exchange.
pub struct Client {
    header: &'static str,
    first_bare: String,
    nonce: String,
    signature: Option<[u8; 32]>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("header", &self.header)
            .field("nonce", &self.nonce)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Returns the exchange and its client-first message, asking for `tls-server-end-point`
    /// binding when `plus`.
    pub fn first(nonce: &[u8; NONCE], plus: bool) -> (Client, Vec<u8>) {
        let header = if plus { PLUS_HEADER } else { "n,," };
        let nonce = base64(nonce);
        let first_bare = format!("n=,r={nonce}");
        let message = format!("{header}{first_bare}").into_bytes();
        let client = Client {
            header,
            first_bare,
            nonce,
            signature: None,
        };
        (client, message)
    }

    /// Answer the server-first message `challenge` with the client-final message, proving
    /// `password` and binding the channel whose binding data is `channel`.
    pub fn last(
        &mut self,
        password: &str,
        challenge: &[u8],
        channel: &[u8],
    ) -> Result<Vec<u8>, Failure> {
        let text = std::str::from_utf8(challenge).map_err(|_| Failure::Malformed)?;
        let AttrBefore { value: nonce, rest } = attr_before(text, 'r')?;
        let AttrBefore { value: salt, rest } = attr_before(rest, 's')?;
        let (iterations, _) = attr(rest, 'i')?;
        if !nonce.starts_with(&self.nonce) || !printable_nonce(nonce) {
            return Err(Failure::Nonce);
        }
        let salt = unbase64(salt).ok_or(Failure::Malformed)?;
        let iterations: u32 = iterations.parse().map_err(|_| Failure::Malformed)?;
        if !CLIENT_ITERATIONS.contains(&iterations) {
            return Err(Failure::Iterations);
        }
        let mut bound = self.header.as_bytes().to_vec();
        if self.header == PLUS_HEADER {
            bound.extend_from_slice(channel);
        }
        let without = format!("c={},r={nonce}", base64(&bound));
        let auth = format!("{},{text},{without}", self.first_bare);
        let Proved { proof, signature } = prove(password, &salt, iterations, auth.as_bytes());
        self.signature = Some(signature);
        Ok(format!("{without},p={}", base64(&proof)).into_bytes())
    }

    /// Check the server-final message `last`, which proves the server holds the verifier.
    pub fn verify(&self, last: &[u8]) -> Result<(), Failure> {
        let text = std::str::from_utf8(last).map_err(|_| Failure::Malformed)?;
        let (v, rest) = attr(text, 'v')?;
        let got = unbase64(v).filter(|_| rest.is_none());
        match (got, self.signature) {
            (Some(got), Some(want)) if same(&got, &want) => Ok(()),
            _ => Err(Failure::Signature),
        }
    }
}

/// What a password proves over an AuthMessage.
struct Proved {
    /// The client's.
    proof: [u8; 32],
    /// The server's.
    signature: [u8; 32],
}

/// Returns the client proof and the server signature of `password` over `auth`, the
/// AuthMessage of RFC 5802.
fn prove(password: &str, salt: &[u8], iterations: u32, auth: &[u8]) -> Proved {
    let salted = salted(password, salt, iterations);
    let client_key = hmac(&salted, b"Client Key");
    let stored = Sha256::digest(client_key);
    let signature = hmac(&stored, auth);
    let mut proof = client_key;
    for (p, s) in proof.iter_mut().zip(signature) {
        *p ^= s;
    }
    Proved {
        proof,
        signature: hmac(&hmac(&salted, b"Server Key"), auth),
    }
}

#[cfg(test)]
#[path = "tests/scram.rs"]
mod tests;

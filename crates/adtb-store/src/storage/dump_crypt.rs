//! The sealing of an encrypted dump: a key derived from a passphrase by Argon2id, and each entry
//! a STREAM of XChaCha20-Poly1305 chunks under a nonce prefix of its own.

use std::fmt;

use argon2::{Algorithm, Argon2, Block, Params, Version};
use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::stream::{DecryptorBE32, EncryptorBE32};
use chacha20poly1305::aead::{KeyInit, Payload};
use zeroize::Zeroizing;

use crate::runtime::Entropy;

/// The plaintext bytes of every chunk of an entry but its last.
const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
/// XChaCha20's 24-byte nonce less STREAM's 32-bit counter and last-chunk flag.
const PREFIX: usize = 19;
pub(super) const SALT: usize = 16;

/// A passphrase, zeroed on drop. Its `Debug` prints none of its text, and it has no `Display`.
pub struct Passphrase(Zeroizing<String>);

impl fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Passphrase(..)")
    }
}

impl Passphrase {
    pub fn new(text: String) -> Passphrase {
        Passphrase(Zeroizing::new(text))
    }
}

/// The Argon2id parameters a key is derived under: memory in KiB, passes and lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kdf {
    pub m: u32,
    pub t: u32,
    pub p: u32,
}

impl Kdf {
    pub const DUMP: Kdf = Kdf {
        m: 65536,
        t: 3,
        p: 4,
    };

    /// Returns whether a restore derives a key under these parameters: at most four times the
    /// memory of [`Kdf::DUMP`], about three times its passes and four times its lanes, the most a
    /// crafted manifest may make a restore spend.
    fn bounded(self) -> bool {
        self.m <= 262_144 && self.t <= 10 && self.p <= 16
    }

    /// Returns the parameters the manifest line `kdf argon2id m t p` states, when they are
    /// [`Kdf::bounded`].
    pub fn read(line: &str) -> Option<Kdf> {
        let mut words = line
            .strip_prefix("kdf argon2id ")?
            .split(' ')
            .map(str::parse);
        let kdf = Kdf {
            m: words.next()?.ok()?,
            t: words.next()?.ok()?,
            p: words.next()?.ok()?,
        };
        (words.next().is_none() && kdf.bounded()).then_some(kdf)
    }
}

/// Returns the plaintext bytes of a sealed entry of `len` bytes.
pub(super) fn opened_len(len: u64) -> u64 {
    let body = len.saturating_sub(PREFIX as u64);
    let chunks = body.div_ceil((CHUNK + TAG) as u64);
    body.saturating_sub(chunks * TAG as u64)
}

pub(super) struct DumpKey(XChaCha20Poly1305);

impl DumpKey {
    /// Returns the key `phrase` derives under `kdf` and `salt`, or `None` when Argon2id refuses
    /// the parameters.
    pub(super) fn derive(phrase: &Passphrase, kdf: Kdf, salt: &[u8; SALT]) -> Option<DumpKey> {
        let params = Params::new(kdf.m, kdf.t, kdf.p, Some(32)).ok()?;
        let mut memory = Zeroizing::new(vec![Block::default(); params.block_count()]);
        let mut key = Zeroizing::new([0; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into_with_memory(phrase.0.as_bytes(), salt, &mut *key, &mut *memory)
            .ok()?;
        Some(DumpKey(XChaCha20Poly1305::new((&*key).into())))
    }

    /// Returns `plain` sealed under a fresh nonce prefix drawn from `rt`, each chunk
    /// authenticating `ad`.
    pub(super) fn seal(&self, rt: &impl Entropy, ad: &[u8], plain: &[u8]) -> Vec<u8> {
        let (mut sealer, mut out) = self.sealer(rt, ad);
        sealer.push(plain, &mut out);
        sealer.finish(&mut out);
        out
    }

    /// Returns a sealer of an entry under a fresh nonce prefix drawn from `rt`, each chunk
    /// authenticating `ad`, and the bytes the sealed entry starts with.
    pub(super) fn sealer(&self, rt: &impl Entropy, ad: &[u8]) -> (Sealer, Vec<u8>) {
        let mut prefix = [0; PREFIX];
        rt.fill(&mut prefix);
        let stream = EncryptorBE32::from_aead(self.0.clone(), (&prefix).into());
        let sealer = Sealer {
            stream,
            ad: ad.to_vec(),
            plain: Vec::new(),
        };
        (sealer, prefix.to_vec())
    }

    /// Returns what [`DumpKey::seal`] sealed as `sealed` under `ad`, or `None` on a chunk failing
    /// to authenticate or on chunks ending before a last one.
    pub(super) fn open(&self, ad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let mut opener = self.opener(ad, sealed.len())?;
        let mut plain = Vec::new();
        opener.push(sealed, &mut plain)?;
        opener.finish().then_some(plain)
    }

    /// Returns an opener of a sealed entry of `len` bytes under `ad`, or `None` when no sealed
    /// entry has that length.
    pub(super) fn opener(&self, ad: &[u8], len: usize) -> Option<Opener> {
        let body = len.checked_sub(PREFIX)?.checked_sub(TAG)?;
        Some(Opener {
            key: self.0.clone(),
            stream: None,
            ad: ad.to_vec(),
            held: Vec::new(),
            left: PREFIX + body + TAG,
        })
    }
}

/// An entry being sealed: the plaintext of its last chunk held until the next byte or its end.
pub(super) struct Sealer {
    stream: EncryptorBE32<XChaCha20Poly1305>,
    ad: Vec<u8>,
    plain: Vec<u8>,
}

impl Sealer {
    /// Seal `plain` as the next bytes of the entry, appending each whole chunk to `out`.
    ///
    /// Postcondition: the sealer holds at most [`CHUNK`] bytes.
    pub(super) fn push(&mut self, mut plain: &[u8], out: &mut Vec<u8>) {
        let full = "an entry holds fewer than 2^32 chunks";
        while !plain.is_empty() {
            let take = (CHUNK - self.plain.len()).min(plain.len());
            if take == 0 {
                let msg = &self.plain[..];
                let aad = &self.ad;
                out.extend(self.stream.encrypt_next(Payload { msg, aad }).expect(full));
                self.plain.clear();
                continue;
            }
            self.plain.extend_from_slice(&plain[..take]);
            plain = &plain[take..];
        }
    }

    /// Seal the entry's last chunk to `out`.
    pub(super) fn finish(self, out: &mut Vec<u8>) {
        let full = "an entry holds fewer than 2^32 chunks";
        let (msg, aad) = (&self.plain[..], &self.ad[..]);
        out.extend(self.stream.encrypt_last(Payload { msg, aad }).expect(full));
    }
}

/// A sealed entry being opened: the sealed bytes of its next chunk held until it is whole.
pub(super) struct Opener {
    key: XChaCha20Poly1305,
    stream: Option<DecryptorBE32<XChaCha20Poly1305>>,
    ad: Vec<u8>,
    held: Vec<u8>,
    /// The sealed bytes not yet pushed.
    left: usize,
}

impl Opener {
    /// Open the next bytes `sealed` of the entry, appending the plaintext of each chunk that
    /// authenticates to `out`. Returns `None` on a chunk failing to authenticate or bytes past
    /// the entry's length.
    ///
    /// Postcondition: the opener holds at most a chunk and its tag.
    pub(super) fn push(&mut self, mut sealed: &[u8], out: &mut Vec<u8>) -> Option<()> {
        self.left = self.left.checked_sub(sealed.len())?;
        while !sealed.is_empty() {
            let Some(stream) = &mut self.stream else {
                let take = (PREFIX - self.held.len()).min(sealed.len());
                self.held.extend_from_slice(&sealed[..take]);
                sealed = &sealed[take..];
                if self.held.len() == PREFIX {
                    let prefix = &self.held[..];
                    let key = self.key.clone();
                    self.stream = Some(DecryptorBE32::from_aead(key, prefix.into()));
                    self.held.clear();
                }
                continue;
            };
            let whole = CHUNK + TAG;
            let take = (whole - self.held.len()).min(sealed.len());
            self.held.extend_from_slice(&sealed[..take]);
            sealed = &sealed[take..];
            let last = sealed.is_empty() && self.left == 0;
            if self.held.len() == whole && !last {
                let (msg, aad) = (&self.held[..], &self.ad[..]);
                out.extend(stream.decrypt_next(Payload { msg, aad }).ok()?);
                self.held.clear();
            }
        }
        if self.left == 0 {
            let stream = self.stream.take()?;
            let (msg, aad) = (&self.held[..], &self.ad[..]);
            out.extend(stream.decrypt_last(Payload { msg, aad }).ok()?);
            self.held.clear();
        }
        Some(())
    }

    /// Returns whether the whole entry was pushed and opened.
    pub(super) fn finish(&self) -> bool {
        self.left == 0 && self.stream.is_none() && self.held.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter(std::sync::atomic::AtomicU64);

    impl Entropy for Counter {
        fn next_u64(&self) -> u64 {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        }
    }

    fn key(phrase: &str) -> DumpKey {
        let kdf = Kdf { m: 8, t: 1, p: 1 };
        DumpKey::derive(&Passphrase::new(phrase.to_owned()), kdf, &[7; SALT]).unwrap()
    }

    fn sealed(len: usize) -> (Vec<u8>, Vec<u8>) {
        let plain: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let sealed = key("k").seal(&Counter(0.into()), b"data/a", &plain);
        (plain, sealed)
    }

    #[test]
    fn an_entry_opens_whole_across_chunk_boundaries() {
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK + 5] {
            let (plain, sealed) = sealed(len);
            let chunks = len.saturating_sub(1) / CHUNK + 1;
            assert_eq!(PREFIX + len + chunks * TAG, sealed.len(), "{len}");
            assert_eq!(
                Some(&plain),
                key("k").open(b"data/a", &sealed).as_ref(),
                "{len}"
            );
            assert_eq!(len as u64, opened_len(sealed.len() as u64), "{len}");
            for piece in [7, 4096] {
                let mut opener = key("k").opener(b"data/a", sealed.len()).unwrap();
                let mut opened = Vec::new();
                for bytes in sealed.chunks(piece) {
                    opener.push(bytes, &mut opened).unwrap();
                }
                assert!(opener.finish(), "{len} in pieces of {piece}");
                assert_eq!(plain, opened, "{len} in pieces of {piece}");
            }
        }
    }

    #[test]
    fn an_entry_cut_at_a_chunk_reordered_or_flipped_does_not_open() {
        let (_, sealed) = sealed(2 * CHUNK + 5);
        let whole = CHUNK + TAG;
        let cut = &sealed[..PREFIX + 2 * whole];
        let mut swapped = sealed.clone();
        swapped[PREFIX..PREFIX + 2 * whole].rotate_left(whole);
        let mut flipped = sealed.clone();
        flipped[PREFIX + whole + 3] ^= 1;
        for (name, bad) in [("cut", cut), ("swapped", &swapped), ("flipped", &flipped)] {
            assert_eq!(None, key("k").open(b"data/a", bad), "{name}");
        }
        assert_eq!(None, key("k").open(b"data/a", &sealed[..PREFIX]));
    }
}

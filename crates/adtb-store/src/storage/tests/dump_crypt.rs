use adtb_testkit::Rng;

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

/// The spellings of a piece of a passphrase, all of one NFC. No two pieces share an NFC, and some
/// share an NFKC.
const PIECES: [&[&str]; 9] = [
    &["\u{e9}", "e\u{301}"],
    &["\u{c5}", "A\u{30a}", "\u{212b}"],
    &["\u{d55c}", "\u{1112}\u{1161}\u{11ab}"],
    &["q\u{323}\u{301}", "q\u{301}\u{323}"],
    &["\u{1d158}\u{1d165}\u{1d16e}", "\u{1d160}"],
    &["e"],
    &["A"],
    &["fi"],
    &["\u{fb01}"],
];

#[test]
fn an_entry_opens_under_each_spelling_of_its_passphrase_and_under_no_other_passphrase() {
    let mut rng = Rng::new(1);
    let mut respelled = 0;
    for _ in 0..200 {
        let pieces: Vec<usize> = (0..=rng.below(6))
            .map(|_| rng.below(PIECES.len() as u64) as usize)
            .collect();
        let mut spelled =
            |pieces: &[usize]| -> String { pieces.iter().map(|&p| *rng.pick(PIECES[p])).collect() };
        let (first, second) = (spelled(&pieces), spelled(&pieces));
        let sealed = key(&first).seal(&Counter(0.into()), b"entry", b"rows");
        let opened = key(&second).open(b"entry", &sealed);
        assert_eq!(Some(b"rows".to_vec()), opened, "{first:?} {second:?}");
        respelled += usize::from(first != second);

        let mut others = pieces.clone();
        let at = rng.below(pieces.len() as u64) as usize;
        others[at] = (pieces[at] + 1 + rng.below(PIECES.len() as u64 - 1) as usize) % PIECES.len();
        let other: String = others.iter().map(|&p| *rng.pick(PIECES[p])).collect();
        let opened = key(&other).open(b"entry", &sealed);
        assert_eq!(None, opened, "{first:?} {other:?}");
    }
    assert!(respelled >= 60, "{respelled} passphrases spelled two ways");
}

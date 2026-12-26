use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use super::Tm;

/// Terms of one arena.
pub(crate) type TmSet = HashSet<Tm, BuildHasherDefault<PlaceHasher>>;

/// A value for each of some terms of one arena.
pub(crate) type TmMap<V> = HashMap<Tm, V, BuildHasherDefault<PlaceHasher>>;

/// Hashes the place of a term in its arena, which the builder gives in order and no text chooses.
#[derive(Debug, Default)]
pub(crate) struct PlaceHasher(u64);

impl Hasher for PlaceHasher {
    fn write(&mut self, _: &[u8]) {
        unreachable!("a term hashes as its place alone")
    }

    fn write_u32(&mut self, place: u32) {
        self.0 = u64::from(place).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

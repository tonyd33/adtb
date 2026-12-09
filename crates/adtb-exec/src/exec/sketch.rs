//! Estimates of how many distinct values a column holds, and what `explain` estimates from them.

use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};

use crate::plan::HeapId;

use super::value::Val;

/// The values a sketch counts exactly before it keeps only registers.
const EXACT: usize = 4096;
/// The bits of a value's hash that choose its register.
const BITS: u32 = 12;
const REGISTERS: usize = 1 << BITS;

/// An estimate of how many distinct values it was given: exact up to 4096 distinct hashes, then a
/// HyperLogLog of 4096 registers, whose relative error is about 1.6%.
#[derive(Clone, Debug)]
pub enum Sketch {
    Exact(HashSet<u64>),
    Registers(Box<[u8; REGISTERS]>),
}

impl Default for Sketch {
    fn default() -> Sketch {
        Sketch::Exact(HashSet::new())
    }
}

/// Fowler, Noll and Vo's hash of the bytes written, each byte xored in before the multiply, its
/// result mixed.
struct Fnv(u64);

impl Hasher for Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        let mut z = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

fn hashed(v: &Val) -> u64 {
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    v.hash(&mut h);
    h.finish()
}

fn register(regs: &mut [u8; REGISTERS], hash: u64) {
    let at = (hash >> (64 - BITS)) as usize;
    let rest = hash << BITS;
    let rank = u8::try_from(rest.leading_zeros().min(64 - BITS) + 1).expect("a rank is at most 53");
    regs[at] = regs[at].max(rank);
}

impl Sketch {
    /// Count `v`.
    pub fn add(&mut self, v: &Val) {
        self.add_hash(hashed(v));
    }

    fn add_hash(&mut self, hash: u64) {
        match self {
            Sketch::Exact(seen) => {
                seen.insert(hash);
                if seen.len() > EXACT {
                    let mut regs = Box::new([0; REGISTERS]);
                    for h in seen.iter() {
                        register(&mut regs, *h);
                    }
                    *self = Sketch::Registers(regs);
                }
            }
            Sketch::Registers(regs) => register(regs, hash),
        }
    }

    /// Returns the sketch of the values both `self` and `other` were given.
    pub fn merged(&self, other: &Sketch) -> Sketch {
        let mut out = self.clone();
        match other {
            Sketch::Exact(seen) => {
                for h in seen {
                    out.add_hash(*h);
                }
            }
            Sketch::Registers(theirs) => {
                let mut regs = match out {
                    Sketch::Registers(r) => r,
                    Sketch::Exact(seen) => {
                        let mut r = Box::new([0; REGISTERS]);
                        for h in &seen {
                            register(&mut r, *h);
                        }
                        r
                    }
                };
                for (r, t) in regs.iter_mut().zip(theirs.iter()) {
                    *r = (*r).max(*t);
                }
                out = Sketch::Registers(regs);
            }
        }
        out
    }

    /// Returns the estimated number of distinct values the sketch was given.
    pub fn distinct(&self) -> f64 {
        match self {
            Sketch::Exact(seen) => seen.len() as f64,
            Sketch::Registers(regs) => {
                let m = REGISTERS as f64;
                let alpha = 0.7213 / (1.0 + 1.079 / m);
                let sum: f64 = regs.iter().map(|r| (-f64::from(*r)).exp2()).sum();
                let raw = alpha * m * m / sum;
                let zeros = regs.iter().filter(|r| **r == 0).count();
                if raw <= 2.5 * m && zeros > 0 {
                    m * (m / zeros as f64).ln()
                } else {
                    raw
                }
            }
        }
    }
}

/// The values a [`Frequent`] counts at once.
const COUNTED: usize = 8;

/// The most frequent values among those it was given, by the Misra-Gries summary of 8 counters:
/// a value given more than a ninth of the times is among them, and each count is at most its
/// value's true count and exact when it was given at most 8 distinct values.
#[derive(Clone, Debug, Default)]
pub struct Frequent(BTreeMap<Val, u64>);

impl Frequent {
    /// Count `v`.
    pub fn add(&mut self, v: &Val) {
        if let Some(n) = self.0.get_mut(v) {
            *n += 1;
        } else if self.0.len() < COUNTED {
            self.0.insert(v.clone(), 1);
        } else {
            self.0.retain(|_, n| {
                *n -= 1;
                *n > 0
            });
        }
    }

    /// Returns each value counted with its count.
    pub fn counted(&self) -> impl Iterator<Item = (&Val, u64)> {
        self.0.iter().map(|(v, n)| (v, *n))
    }
}

/// What `explain` estimates from: for each heap gathered, its live rows and a sketch of each of
/// its rows' fields, by field name.
#[derive(Clone, Debug, Default)]
pub struct Estimates(BTreeMap<HeapId, (u64, BTreeMap<String, Sketch>)>);

impl Estimates {
    /// Estimate from `rows` live rows of heap `h`, whose fields' values `fields` sketches.
    pub fn insert(&mut self, h: HeapId, rows: u64, fields: BTreeMap<String, Sketch>) {
        self.0.insert(h, (rows, fields));
    }

    /// Returns the live rows of heap `h`, when it was gathered.
    pub fn rows(&self, h: HeapId) -> Option<u64> {
        self.0.get(&h).map(|(rows, _)| *rows)
    }

    /// Returns the sketch of field `name` of heap `h`, when it was gathered.
    pub fn field(&self, h: HeapId, name: &str) -> Option<&Sketch> {
        self.0.get(&h).and_then(|(_, fields)| fields.get(name))
    }
}

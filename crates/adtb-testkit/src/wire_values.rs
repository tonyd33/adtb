//! Draw types and values of the wire.

use std::cell::Cell;
use std::collections::BTreeSet;

use adtb_wire::wire::{self, Ctor, Field, Space, Type, Value, Writer, encode};

use crate::Rng;

/// The bytes a reader asked for, all given.
#[derive(Debug, Default)]
pub struct Asked(pub Cell<usize>);

impl Space for Asked {
    fn take(&self, bytes: usize) -> wire::Result<()> {
        self.0.set(self.0.get() + bytes);
        Ok(())
    }
}

fn int(rng: &mut Rng, min: i64, max: i64) -> i64 {
    match rng.below(4) {
        0 => min,
        1 => max,
        _ => {
            let span = max.abs_diff(min).saturating_add(1);
            min.wrapping_add_unsigned(if span == 0 {
                rng.next_u64()
            } else {
                rng.below(span)
            })
        }
    }
}

fn name(rng: &mut Rng) -> String {
    const PARTS: [&str; 6] = ["a", "b", "é", "zz", "ñame", "x1"];
    (0..=rng.below(2))
        .map(|_| PARTS[rng.below(6) as usize])
        .collect()
}

fn gen_fields(rng: &mut Rng, depth: u32) -> Vec<Field> {
    (0..rng.below(4))
        .map(|i| Field {
            name: format!("{}{i}", name(rng)),
            ty: gen_type(rng, depth + 1),
        })
        .collect()
}

/// Returns a wire type, a scalar at a depth of 4 or more.
pub fn gen_type(rng: &mut Rng, depth: u32) -> Type {
    let leaf = depth >= 4;
    match rng.below(if leaf { 18 } else { 24 }) {
        0 => Type::I8,
        1 => Type::I16,
        2 => Type::I32,
        3 => Type::I64,
        4 => Type::F32,
        5 => Type::F64,
        6 => Type::Decimal(rng.below(39) as u8),
        7 => Type::Text,
        8 => Type::Bytes,
        9 => Type::Instant,
        10 => Type::Date,
        11 => Type::Time,
        12 => Type::DateTime,
        13 => Type::ZonedDateTime,
        14 => Type::Duration,
        15 => Type::Period,
        16 => Type::SortKey,
        17 => Type::Uuid,
        18 | 19 => Type::Record {
            name: if rng.below(2) == 0 {
                String::new()
            } else {
                name(rng)
            },
            fields: gen_fields(rng, depth),
        },
        20 => {
            let mut tags: Vec<u64> = Vec::new();
            while tags.len() < 1 + rng.below(4) as usize {
                let t = [1, 2, 3, 127, 128, 1040, 16384, u64::MAX][rng.below(8) as usize];
                if !tags.contains(&t) {
                    tags.push(t);
                }
            }
            Type::Sum {
                name: name(rng),
                ctors: tags
                    .into_iter()
                    .map(|tag| Ctor {
                        tag,
                        name: name(rng),
                        fields: gen_fields(rng, depth),
                    })
                    .collect(),
            }
        }
        21 => Type::Set(Box::new(gen_type(rng, depth + 1))),
        22 => Type::Key {
            relation: name(rng),
            ctors: (0..rng.below(3)).map(|i| 1024 + i).collect(),
            value: Box::new(gen_type(rng, depth + 1)),
        },
        _ => Type::Newtype {
            name: name(rng),
            inner: Box::new(gen_type(rng, depth + 1)),
        },
    }
}

fn gen_text(rng: &mut Rng) -> String {
    (0..rng.below(4)).map(|_| name(rng)).collect()
}

fn gen_bytes(rng: &mut Rng) -> Vec<u8> {
    (0..rng.below(5)).map(|_| rng.next_u64() as u8).collect()
}

/// Returns a value of `ty`.
pub fn gen_value(rng: &mut Rng, ty: &Type) -> Value {
    match ty {
        Type::I8 => Value::Int(int(rng, i8::MIN.into(), i8::MAX.into())),
        Type::I16 => Value::Int(int(rng, i16::MIN.into(), i16::MAX.into())),
        Type::I32 => Value::Int(int(rng, i32::MIN.into(), i32::MAX.into())),
        Type::I64 => Value::Int(int(rng, i64::MIN, i64::MAX)),
        Type::F32 => Value::F32(
            [f32::NAN, f32::INFINITY, 0.0, -1.5, f32::MIN_POSITIVE][rng.below(5) as usize],
        ),
        Type::F64 => {
            Value::F64([f64::NAN, f64::NEG_INFINITY, 0.0, 2.25, f64::MAX][rng.below(5) as usize])
        }
        Type::Decimal(_) => Value::Decimal(i128::from(int(rng, i64::MIN, i64::MAX)) << 32),
        Type::Text => Value::Text(gen_text(rng)),
        Type::Bytes => Value::Bytes(gen_bytes(rng)),
        Type::SortKey => Value::SortKey(gen_bytes(rng)),
        Type::Instant => Value::Instant(int(rng, i64::MIN, i64::MAX)),
        Type::Date => Value::Date(int(rng, i32::MIN.into(), i32::MAX.into()) as i32),
        Type::Time => Value::Time(int(rng, 0, 86_399_999_999)),
        Type::DateTime => Value::DateTime(int(rng, i64::MIN, i64::MAX)),
        Type::ZonedDateTime => Value::Zoned {
            local: int(rng, i64::MIN, i64::MAX),
            zone: ["UTC", "Europe/Paris", "America/St_Johns"][rng.below(3) as usize].to_owned(),
            offset: int(rng, -50_400, 50_400) as i32,
        },
        Type::Duration => Value::Duration(int(rng, i64::MIN, i64::MAX)),
        Type::Period => Value::Period {
            months: int(rng, i32::MIN.into(), i32::MAX.into()) as i32,
            days: int(rng, -31, 31) as i32,
        },
        Type::Uuid => Value::Uuid(std::array::from_fn(|_| rng.next_u64() as u8)),
        Type::Record { fields, .. } => {
            Value::Record(fields.iter().map(|f| gen_value(rng, &f.ty)).collect())
        }
        Type::Sum { ctors, .. } => {
            let c = &ctors[rng.below(ctors.len() as u64) as usize];
            Value::Ctor {
                tag: c.tag,
                fields: c.fields.iter().map(|f| gen_value(rng, &f.ty)).collect(),
            }
        }
        Type::Set(elem) => {
            let (mut xs, mut seen) = (Vec::new(), BTreeSet::new());
            for _ in 0..rng.below(4) {
                let x = gen_value(rng, elem);
                let mut w = Writer::new();
                encode(elem, &x, &mut w).expect("a value of its type");
                if seen.insert(w.into_bytes()) {
                    xs.push(x);
                }
            }
            Value::Set(xs)
        }
        Type::Key { value, .. } => gen_value(rng, value),
        Type::Newtype { inner, .. } => gen_value(rng, inner),
    }
}

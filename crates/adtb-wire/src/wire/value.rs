use super::primitives::{Reader, Writer};
use super::{Error, Result, limit};

/// The deepest a type read from a descriptor may nest, each record, sum, constructor field, set,
/// key and newtype a level. Decoding recurses once per level, so a bound keeps a decode of any
/// bytes within a bounded stack.
pub const DEPTH: usize = 256;

/// Returns the levels a type nests, as [`DEPTH`] counts them, whose fields, constructors' fields,
/// set element, key value or wrapped type nest `below`.
pub fn levels(below: impl IntoIterator<Item = usize>) -> usize {
    1 + below.into_iter().max().unwrap_or(0)
}

const CANONICAL_NAN_32: u32 = 0x7fc0_0000;
const CANONICAL_NAN_64: u64 = 0x7ff8_0000_0000_0000;

/// The type a value is encoded at: the shape a result descriptor describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    /// A decimal of this scale.
    Decimal(u8),
    Text,
    Bytes,
    Instant,
    Date,
    Time,
    DateTime,
    ZonedDateTime,
    Duration,
    Period,
    SortKey,
    /// The key value of a relation whose key `uuidv7` generates: sixteen bytes, unprefixed.
    Uuid,
    /// A record, its name empty when it is anonymous, its fields in the order values hold them.
    Record {
        name: String,
        fields: Vec<Field>,
    },
    /// A sum, its name empty when it is anonymous, listing the constructors of its static set. A
    /// value carries its tag exactly when the sum lists two or more.
    Sum {
        name: String,
        ctors: Ctors,
    },
    Set(Box<Type>),
    /// A key of `relation` naming the constructors `ctors`, encoded as its `value`.
    Key {
        relation: String,
        ctors: Vec<u64>,
        value: Box<Type>,
    },
    Newtype {
        name: String,
        inner: Box<Type>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub ty: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ctor {
    pub tag: u64,
    pub name: String,
    pub fields: Vec<Field>,
}

/// The constructors of a sum in the order listed, found by tag through a table made once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ctors {
    listed: Vec<Ctor>,
    /// The places of the constructors in the order of their tags.
    by_tag: Vec<u32>,
}

impl Ctors {
    fn tag(&self, at: &u32) -> u64 {
        self.listed[*at as usize].tag
    }

    /// Returns the constructor of tag `tag`.
    pub fn of(&self, tag: u64) -> Option<&Ctor> {
        let at = self.by_tag.binary_search_by_key(&tag, |at| self.tag(at));
        self.listed.get(self.by_tag[at.ok()?] as usize)
    }

    /// Returns a tag listed twice.
    fn twice(&self) -> Option<u64> {
        let twice = |p: &&[u32]| self.tag(&p[0]) == self.tag(&p[1]);
        self.by_tag.windows(2).find(twice).map(|p| self.tag(&p[0]))
    }
}

impl FromIterator<Ctor> for Ctors {
    fn from_iter<I: IntoIterator<Item = Ctor>>(ctors: I) -> Ctors {
        let listed = Vec::from_iter(ctors);
        let mut by_tag: Vec<u32> = (0..).take(listed.len()).collect();
        by_tag.sort_by_key(|at| listed[*at as usize].tag);
        Ctors { listed, by_tag }
    }
}

impl std::ops::Deref for Ctors {
    type Target = [Ctor];

    fn deref(&self) -> &[Ctor] {
        &self.listed
    }
}

/// A value of a [`Type`]. A newtype's value and a key's are those of the type each wraps; a value
/// of every integer type is an `Int`.
#[derive(Clone, Debug)]
pub enum Value {
    Int(i64),
    F32(f32),
    F64(f64),
    Decimal(i128),
    Text(String),
    Bytes(Vec<u8>),
    Instant(i64),
    Date(i32),
    Time(i64),
    DateTime(i64),
    Zoned {
        local: i64,
        zone: String,
        offset: i32,
    },
    Duration(i64),
    Period {
        months: i32,
        days: i32,
    },
    SortKey(Vec<u8>),
    Uuid([u8; 16]),
    Record(Vec<Value>),
    Ctor {
        tag: u64,
        fields: Vec<Value>,
    },
    /// A set's elements, in any order.
    Set(Vec<Value>),
}

/// Floats compare by their bits, so the canonical NaN equals itself.
impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        use Value as V;
        match (self, other) {
            (V::F32(a), V::F32(b)) => a.to_bits() == b.to_bits(),
            (V::F64(a), V::F64(b)) => a.to_bits() == b.to_bits(),
            (V::Int(a), V::Int(b))
            | (V::Instant(a), V::Instant(b))
            | (V::Time(a), V::Time(b))
            | (V::DateTime(a), V::DateTime(b))
            | (V::Duration(a), V::Duration(b)) => a == b,
            (V::Decimal(a), V::Decimal(b)) => a == b,
            (V::Text(a), V::Text(b)) => a == b,
            (V::Bytes(a), V::Bytes(b)) | (V::SortKey(a), V::SortKey(b)) => a == b,
            (V::Date(a), V::Date(b)) => a == b,
            (
                V::Zoned {
                    local: a,
                    zone: x,
                    offset: o,
                },
                V::Zoned {
                    local: b,
                    zone: y,
                    offset: p,
                },
            ) => a == b && x == y && o == p,
            (V::Period { months, days }, V::Period { months: m, days: d }) => {
                months == m && days == d
            }
            (V::Uuid(a), V::Uuid(b)) => a == b,
            (V::Record(a), V::Record(b)) | (V::Set(a), V::Set(b)) => a == b,
            (V::Ctor { tag, fields }, V::Ctor { tag: t, fields: f }) => tag == t && fields == f,
            _ => false,
        }
    }
}

/// Append `v`, a value of `ty`, in the wire value encoding: a set's elements in ascending order
/// of their encodings, a sum's tag only when it lists two or more constructors.
///
/// Errors:
/// - `NotOfType`: `v` is not of `ty`'s shape, an integer is outside its width, a set holds one
///   encoding twice or a sum lists no constructor of `v`'s tag.
/// - `NonCanonicalFloat`: a NaN other than the canonical quiet NaN, or -0.0.
/// - `NonNfcText`: a text or zone name not in NFC.
pub fn encode(ty: &Type, v: &Value, w: &mut Writer) -> Result<()> {
    match (ty, v) {
        (Type::I8, Value::Int(n)) => w.fixed(&narrow::<i8>(*n)?.to_le_bytes()),
        (Type::I16, Value::Int(n)) => w.fixed(&narrow::<i16>(*n)?.to_le_bytes()),
        (Type::I32, Value::Int(n)) => w.i32(narrow(*n)?),
        (Type::I64, Value::Int(n))
        | (Type::Instant, Value::Instant(n))
        | (Type::Time, Value::Time(n))
        | (Type::DateTime, Value::DateTime(n))
        | (Type::Duration, Value::Duration(n)) => w.i64(*n),
        (Type::F32, Value::F32(x)) => w.u32(canonical_32(x.to_bits())?),
        (Type::F64, Value::F64(x)) => w.u64(canonical_64(x.to_bits())?),
        (Type::Decimal(_), Value::Decimal(n)) => w.fixed(&n.to_le_bytes()),
        (Type::Text, Value::Text(t)) => w.text(t)?,
        (Type::Bytes, Value::Bytes(b)) | (Type::SortKey, Value::SortKey(b)) => w.bytes(b),
        (Type::Date, Value::Date(d)) => w.i32(*d),
        (
            Type::ZonedDateTime,
            Value::Zoned {
                local,
                zone,
                offset,
            },
        ) => {
            w.i64(*local);
            w.text(zone)?;
            w.i32(*offset);
        }
        (Type::Period, Value::Period { months, days }) => {
            w.i32(*months);
            w.i32(*days);
        }
        (Type::Uuid, Value::Uuid(b)) => w.fixed(b),
        (Type::Record { fields, .. }, Value::Record(xs)) => encode_fields(fields, xs, w)?,
        (Type::Sum { ctors, .. }, Value::Ctor { tag, fields }) => {
            let c = ctors.of(*tag).ok_or(Error::NotOfType)?;
            if ctors.len() > 1 {
                w.uvarint(*tag);
            }
            encode_fields(&c.fields, fields, w)?;
        }
        (Type::Set(elem), Value::Set(xs)) => {
            let mut encoded = xs
                .iter()
                .map(|x| {
                    let mut e = Writer::new();
                    encode(elem, x, &mut e).map(|()| e.into_bytes())
                })
                .collect::<Result<Vec<_>>>()?;
            encoded.sort_unstable();
            if encoded.windows(2).any(|p| p[0] == p[1]) {
                return Err(Error::NotOfType);
            }
            w.uvarint(encoded.len() as u64);
            encoded.iter().for_each(|e| w.fixed(e));
        }
        (Type::Key { value: inner, .. } | Type::Newtype { inner, .. }, v) => encode(inner, v, w)?,
        _ => return Err(Error::NotOfType),
    }
    Ok(())
}

fn encode_fields(fields: &[Field], xs: &[Value], w: &mut Writer) -> Result<()> {
    if fields.len() != xs.len() {
        return Err(Error::NotOfType);
    }
    fields
        .iter()
        .zip(xs)
        .try_for_each(|(f, x)| encode(&f.ty, x, w))
}

fn narrow<T: TryFrom<i64>>(n: i64) -> Result<T> {
    T::try_from(n).map_err(|_| Error::NotOfType)
}

fn canonical_32(bits: u32) -> Result<u32> {
    let x = f32::from_bits(bits);
    if (x.is_nan() && bits != CANONICAL_NAN_32) || bits == (-0.0f32).to_bits() {
        return Err(Error::NonCanonicalFloat);
    }
    Ok(bits)
}

fn canonical_64(bits: u64) -> Result<u64> {
    let x = f64::from_bits(bits);
    if (x.is_nan() && bits != CANONICAL_NAN_64) || bits == (-0.0f64).to_bits() {
        return Err(Error::NonCanonicalFloat);
    }
    Ok(bits)
}

/// Returns the value of `ty` that `r` holds next, consuming its bytes; on an error `r` is left
/// where it was.
///
/// Errors: those of `r`'s primitives, `UnknownTag` for a tag the sum does not list,
/// `NonCanonicalFloat`, and `SetOrder` for set elements not in strictly ascending order of their
/// encodings.
pub fn decode(ty: &Type, r: &mut Reader<'_>) -> Result<Value> {
    r.atom(|r| decode_at(ty, r))
}

fn decode_at(ty: &Type, r: &mut Reader<'_>) -> Result<Value> {
    Ok(match ty {
        Type::I8 => Value::Int(i64::from(i8::from_le_bytes([r.u8()?]))),
        Type::I16 => Value::Int(i64::from(i16::from_le_bytes(r.u16()?.to_le_bytes()))),
        Type::I32 => Value::Int(i64::from(r.i32()?)),
        Type::I64 => Value::Int(r.i64()?),
        Type::F32 => Value::F32(f32::from_bits(canonical_32(r.u32()?)?)),
        Type::F64 => Value::F64(f64::from_bits(canonical_64(r.u64()?)?)),
        Type::Decimal(_) => Value::Decimal(i128::from_le_bytes(array(r)?)),
        Type::Text => Value::Text(r.text()?.to_owned()),
        Type::Bytes => Value::Bytes(r.bytes()?.to_vec()),
        Type::SortKey => Value::SortKey(r.bytes()?.to_vec()),
        Type::Instant => Value::Instant(r.i64()?),
        Type::Date => Value::Date(r.i32()?),
        Type::Time => Value::Time(r.i64()?),
        Type::DateTime => Value::DateTime(r.i64()?),
        Type::ZonedDateTime => Value::Zoned {
            local: r.i64()?,
            zone: r.text()?.to_owned(),
            offset: r.i32()?,
        },
        Type::Duration => Value::Duration(r.i64()?),
        Type::Period => Value::Period {
            months: r.i32()?,
            days: r.i32()?,
        },
        Type::Uuid => Value::Uuid(array(r)?),
        Type::Record { fields, .. } => Value::Record(decode_fields(fields, r)?),
        Type::Sum { ctors, .. } => {
            let c = match &**ctors {
                [one] => one,
                _ => {
                    let tag = r.uvarint()?;
                    ctors.of(tag).ok_or(Error::UnknownTag(tag))?
                }
            };
            Value::Ctor {
                tag: c.tag,
                fields: decode_fields(&c.fields, r)?,
            }
        }
        Type::Set(elem) => {
            let mut previous: Option<&[u8]> = None;
            Value::Set(r.list(|r| {
                let start = r.remaining();
                let x = decode_at(elem, r)?;
                let encoded = &start[..start.len() - r.remaining().len()];
                if previous.is_some_and(|p| p >= encoded) {
                    return Err(Error::SetOrder);
                }
                previous = Some(encoded);
                Ok(x)
            })?)
        }
        Type::Key { value: inner, .. } | Type::Newtype { inner, .. } => decode_at(inner, r)?,
    })
}

fn decode_fields(fields: &[Field], r: &mut Reader<'_>) -> Result<Vec<Value>> {
    if fields.is_empty() {
        return Ok(Vec::new());
    }
    r.charge(fields.len() * size_of::<Value>())?;
    let mut values = Vec::with_capacity(fields.len());
    for f in fields {
        values.push(decode_at(&f.ty, r)?);
    }
    Ok(values)
}

fn array<const N: usize>(r: &mut Reader<'_>) -> Result<[u8; N]> {
    let mut out = [0; N];
    out.copy_from_slice(r.take(N)?);
    Ok(out)
}

impl Type {
    /// Append the type's result descriptor.
    ///
    /// Errors: `NonNfcText` for a name not in NFC, and `Limit`, before anything is appended, for a
    /// type nesting deeper than [`DEPTH`].
    pub fn write(&self, w: &mut Writer) -> Result<()> {
        limit("depth", self.depth(), DEPTH)?;
        self.write_descriptor(w)
    }

    /// Returns the levels the type nests, counted as [`DEPTH`] counts them: one for a base type.
    pub fn depth(&self) -> usize {
        match self {
            Type::Record { fields, .. } => levels(fields.iter().map(|f| f.ty.depth())),
            Type::Sum { ctors, .. } => {
                levels(ctors.iter().flat_map(|c| &c.fields).map(|f| f.ty.depth()))
            }
            Type::Set(t) | Type::Key { value: t, .. } | Type::Newtype { inner: t, .. } => {
                levels([t.depth()])
            }
            _ => levels([]),
        }
    }

    fn write_descriptor(&self, w: &mut Writer) -> Result<()> {
        w.u8(self.code());
        match self {
            Type::Decimal(scale) => w.uvarint(u64::from(*scale)),
            Type::Record { name, fields } => {
                w.text(name)?;
                write_fields(fields, w)?;
            }
            Type::Sum { name, ctors } => {
                w.text(name)?;
                w.uvarint(ctors.len() as u64);
                for c in ctors.iter() {
                    w.uvarint(c.tag);
                    w.text(&c.name)?;
                    write_fields(&c.fields, w)?;
                }
            }
            Type::Set(elem) => elem.write_descriptor(w)?,
            Type::Key {
                relation,
                ctors,
                value,
            } => {
                w.text(relation)?;
                w.uvarint(ctors.len() as u64);
                ctors.iter().for_each(|c| w.uvarint(*c));
                value.write_descriptor(w)?;
            }
            Type::Newtype { name, inner } => {
                w.text(name)?;
                inner.write_descriptor(w)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Returns the type the descriptor `r` holds next describes, consuming its bytes; on an error
    /// `r` is left where it was.
    ///
    /// Errors: those of `r`'s primitives, `UnknownDescriptor` for a first byte the descriptors
    /// lack, `DuplicateTag` for a sum listing one tag twice, `EmptySum` for a sum listing none,
    /// and `Limit` for a type nesting deeper than [`DEPTH`].
    pub fn read(r: &mut Reader<'_>) -> Result<Type> {
        r.atom(|r| Type::read_at(r, 1))
    }

    fn read_at(r: &mut Reader<'_>, depth: usize) -> Result<Type> {
        limit("depth", depth, DEPTH)?;
        r.charge(size_of::<Type>())?;
        let code = r.u8()?;
        if let Some(base) = Type::of_code(code) {
            return Ok(base);
        }
        Ok(match code {
            0x07 => Type::Decimal(u8::try_from(r.uvarint()?).map_err(|_| Error::Overflow)?),
            0x20 => Type::Record {
                name: r.text()?.to_owned(),
                fields: read_fields(r, depth)?,
            },
            0x21 => {
                let name = r.text()?.to_owned();
                let ctors = r.list(|r| {
                    Ok(Ctor {
                        tag: r.uvarint()?,
                        name: r.text()?.to_owned(),
                        fields: read_fields(r, depth)?,
                    })
                })?;
                if ctors.is_empty() {
                    return Err(Error::EmptySum);
                }
                r.charge(ctors.len() * 4 * size_of::<u32>())?;
                let ctors = Ctors::from_iter(ctors);
                if let Some(twice) = ctors.twice() {
                    return Err(Error::DuplicateTag(twice));
                }
                Type::Sum { name, ctors }
            }
            0x22 => Type::Set(Box::new(Type::read_at(r, depth + 1)?)),
            0x23 => Type::Key {
                relation: r.text()?.to_owned(),
                ctors: r.list(Reader::uvarint)?,
                value: Box::new(Type::read_at(r, depth + 1)?),
            },
            0x24 => Type::Newtype {
                name: r.text()?.to_owned(),
                inner: Box::new(Type::read_at(r, depth + 1)?),
            },
            other => return Err(Error::UnknownDescriptor(other)),
        })
    }

    /// Returns the first byte of the type's descriptor.
    fn code(&self) -> u8 {
        match self {
            Type::I8 => 0x01,
            Type::I16 => 0x02,
            Type::I32 => 0x03,
            Type::I64 => 0x04,
            Type::F32 => 0x05,
            Type::F64 => 0x06,
            Type::Decimal(_) => 0x07,
            Type::Text => 0x08,
            Type::Bytes => 0x09,
            Type::Instant => 0x0A,
            Type::Date => 0x0B,
            Type::Time => 0x0C,
            Type::DateTime => 0x0D,
            Type::ZonedDateTime => 0x0E,
            Type::Duration => 0x0F,
            Type::Period => 0x10,
            Type::SortKey => 0x11,
            Type::Uuid => 0x12,
            Type::Record { .. } => 0x20,
            Type::Sum { .. } => 0x21,
            Type::Set(_) => 0x22,
            Type::Key { .. } => 0x23,
            Type::Newtype { .. } => 0x24,
        }
    }

    /// Returns the type whose whole descriptor is the byte `code`.
    fn of_code(code: u8) -> Option<Type> {
        Some(match code {
            0x01 => Type::I8,
            0x02 => Type::I16,
            0x03 => Type::I32,
            0x04 => Type::I64,
            0x05 => Type::F32,
            0x06 => Type::F64,
            0x08 => Type::Text,
            0x09 => Type::Bytes,
            0x0A => Type::Instant,
            0x0B => Type::Date,
            0x0C => Type::Time,
            0x0D => Type::DateTime,
            0x0E => Type::ZonedDateTime,
            0x0F => Type::Duration,
            0x10 => Type::Period,
            0x11 => Type::SortKey,
            0x12 => Type::Uuid,
            _ => return None,
        })
    }
}

/// The body of a ResultType message: the element type of an item's result and whether its rows
/// come in the order of an `order by`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultType {
    pub ty: Type,
    pub ordered: bool,
}

impl ResultType {
    /// Append the body: the descriptor of `ty`, then the ordered flag, 1 or 0.
    ///
    /// Errors: `NonNfcText` for a name not in NFC.
    pub fn write(&self, w: &mut Writer) -> Result<()> {
        self.ty.write(w)?;
        w.u8(u8::from(self.ordered));
        Ok(())
    }

    /// Returns the body `r` holds next, consuming its bytes; on an error `r` is left where it was.
    ///
    /// Errors: those of [`Type::read`], and `InvalidOrdered` for a flag other than 0 or 1.
    pub fn read(r: &mut Reader<'_>) -> Result<ResultType> {
        r.atom(|r| {
            let ty = Type::read_at(r, 1)?;
            let ordered = match r.u8()? {
                0 => false,
                1 => true,
                other => return Err(Error::InvalidOrdered(other)),
            };
            Ok(ResultType { ty, ordered })
        })
    }
}

fn write_fields(fields: &[Field], w: &mut Writer) -> Result<()> {
    w.uvarint(fields.len() as u64);
    fields.iter().try_for_each(|f| {
        w.text(&f.name)?;
        f.ty.write_descriptor(w)
    })
}

fn read_fields(r: &mut Reader<'_>, depth: usize) -> Result<Vec<Field>> {
    r.list(|r| {
        Ok(Field {
            name: r.text()?.to_owned(),
            ty: Type::read_at(r, depth + 1)?,
        })
    })
}
